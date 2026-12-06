//! Semantic IR for the first generic-dispatch Interloko slice.

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use crate::ast;
use crate::diagnostic::{Diagnostic, DiagnosticArg, DiagnosticCode};
use crate::identity::{DefinitionId, DefinitionKind, SourceFileId};
use crate::promotion;
use crate::syntax::Span;

mod built_in;
mod collection;
mod iteration;
mod keywords;
mod library;
mod slot_init;
pub use collection::{BUILTIN_METHODS, BuiltinMethod, CollectionFunction, MethodKey};
mod text;
use keywords::{KeywordDefault, KeywordSignature};
pub use text::{NAMED_TEXT_FUNCTIONS, TextClasses, text_function_name, text_functions_for_name};

/// The built-in collections, by how their operations work.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum CollectionKind {
    /// A `<vector>` or `<stretchy-vector>`, keyed by `<integer>` index.
    Vector,
    /// A `<table>`, keyed by any object.
    Table,
    /// A `<string>`, keyed by `<string-position>`.
    String,
}

use interloko_model::contract::{CallableContract, Contract, ContractPosition, ValueContract};
use interloko_model::sealing::Sealing;
pub use interloko_model::type_object::{SingletonValue, TypeObject};
use interloko_model::types::{Atom, IntRange, Type};

pub use interloko_model::condition::ConditionClass;
pub use interloko_model::{
    BuiltinValueClass, ClassId, FloatBits, GenericFunctionId, LimitedInteger, MethodId, Number32,
    OBJECT_CLASS_ID, SingleFloatBits, SlotId,
};
pub use interloko_runtime::{FloatFunction, IntegerDivision, Rounding, TextFunction};

mod calls;
mod control;
mod declarations;
mod kernel;
mod objects;
#[cfg(test)]
mod tests;
mod types;

use calls::{keyword_names, name_keyword_mismatches, split_keywords, with_lets};
use control::{Conditional, arm_refs};
use declarations::{
    check_collection_method_overrides, check_slot_getter_overrides, is_unresolved_specializer,
    operator_generic, slot_setter_name,
};
use kernel::{float_call_kind, intrinsic_arity, intrinsic_expected_name, intrinsic_for_name};
pub(crate) use types::limited_type_name;
use types::{
    ClassTable, SignatureValue, assign_check_sites, class_depth_in_classes,
    generic_param_boxes_scalars_in, inheritance_distance_in_classes, integer_range_of,
    integer_types_differ, is_same_or_subclass_in_classes, is_unboxed_value_class_in,
    join_arm_kinds, join_kind, kind_holds, kind_type_in, method_applies_to_classes_in_classes,
    method_more_specific_in_classes, read_kind, read_kinds, select_method_for_classes_in_methods,
    superclass_chain_in_classes, union_holds,
};

/// The diagnostic for a definition of `name`, which the kernel reserves.
fn reserved_name(name: &str, span: Span) -> Diagnostic {
    Diagnostic::error(span, DiagnosticCode::ReservedName)
        .with_arg(DiagnosticArg::text("name", name.to_string()))
}

/// Durable direct function identifier within a semantic module.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct FunctionId(
    /// Zero-based function index.
    pub u32,
);

/// Durable anonymous closure identifier within a semantic module.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct ClosureId(
    /// Zero-based closure index.
    pub u32,
);

/// Durable top-level constant identifier within a semantic module.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct ConstantId(
    /// Zero-based constant index.
    pub u32,
);

/// A union type a declaration names, an index into [`Module::unions`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub struct UnionId(
    /// Zero-based index.
    pub u32,
);

/// Durable local identifier within a semantic function or method.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct LocalId(
    /// Zero-based local index.
    pub u32,
);

/// Durable capture identifier within a semantic closure.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct CaptureId(
    /// Zero-based capture index.
    pub u32,
);

/// Check site identifier within its owning definition.
///
/// Every expression that leaves a runtime check has one: generic calls,
/// casts, instance tests, numeric conversions, and integer arithmetic.
/// Semantic lowering numbers them densely, in evaluation order, per tree
/// root: a function, method, or constant body (closures inside it share its
/// numbering), or a slot initializer. A site id therefore depends only on its
/// owner's own body, so `(owner definition, site)` names one check across
/// edits to other definitions. Typing decisions, dispatch-site records, and
/// runtime blame key on that pair.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub struct SiteId(
    /// Zero-based site index within the owner.
    pub u32,
);

impl SiteId {
    /// Placeholder carried until [`assign_check_sites`] numbers the owner.
    const PENDING: Self = Self(u32::MAX);
}

impl core::fmt::Display for SiteId {
    /// Renders the id as `s<index>`, such as `s3`.
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(formatter, "s{}", self.0)
    }
}

/// Stable class identifier within a [`HostMetaRegistry`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct HostClassId(
    /// Zero-based host-backed class index.
    pub u32,
);

/// Stable slot identifier within a host-backed class declaration.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct HostSlotId(
    /// Zero-based host-backed slot index within the host class.
    pub u32,
);

/// Stable host-backed function identifier within a [`HostMetaRegistry`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct HostFunctionId(
    /// Zero-based host-backed function index.
    pub u32,
);

/// Statically known callable value.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum KnownCallable {
    /// A direct source function.
    DirectFunction(FunctionId),
    /// A generic function dispatcher, a slot's getter among them.
    GenericFunction(GenericFunctionId),
}

/// Semantic value category for this slice.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ValueKind {
    /// Top value category corresponding to source `<object>`.
    Any,
    /// Signed integer value.
    I64,
    /// IEEE 754 binary64 float value corresponding to source `<float>`.
    F64,
    /// `<i32>` integer: an `<integer>` known to fit in 32 signed bits.
    I32,
    /// `<u32>` integer: an `<integer>` known to fit in 32 unsigned bits.
    U32,
    /// IEEE 754 binary32 float value, source `<single-float>`.
    F32,
    /// Boolean value.
    Bool,
    /// `<character>`: an unboxed Unicode scalar value.
    Char,
    /// `<string-position>`: an unboxed byte offset into a string, which the
    /// string operations check wherever it is used.
    Position,
    /// Runtime string object.
    String(ClassId),
    /// Runtime interned symbol object.
    Symbol(ClassId),
    /// Runtime immutable vector object.
    Vector(ClassId),
    /// Runtime object with statically known nominal class.
    Object(ClassId),
    /// Class metaobject for this class or one of its subclasses: a class
    /// literal names its class exactly, but `class-of` records only the
    /// static bound of its operand.
    ClassObject(ClassId),
    /// Generic-function metaobject naming a statically known generic.
    GenericFunctionObject(GenericFunctionId),
    /// Method metaobject naming a statically known method.
    MethodObject(MethodId),
    /// Slot descriptor metaobject naming a statically known effective slot.
    SlotDescriptorObject {
        /// Class whose effective slot is described.
        class: ClassId,
        /// Effective slot described by this value.
        slot: SlotId,
    },
    /// First-class callable value with a runtime closure representation.
    Callable,
    /// Compile-time-known callable object.
    KnownCallable(KnownCallable),
    /// Invalid or unknown value.
    Error,
    /// A declaration's union type, such as `false-or(<node>)` or
    /// `type-union(<integer>, singleton(#f))`: [`Module::unions`] holds its
    /// members. Its values are boxed `<object>`s, checked against the union
    /// where they meet the declaration ([`Expr::CheckUnion`]), and an
    /// expression reading the declaration has [`Self::Any`]; only a union
    /// check has this kind.
    Union(UnionId),
}

impl ValueKind {
    /// Returns whether this is an unboxed number: `<integer>`, `<i32>`,
    /// `<u32>`, `<double-float>` or `<single-float>`.
    #[must_use]
    pub const fn is_number(self) -> bool {
        matches!(
            self,
            Self::I64 | Self::F64 | Self::I32 | Self::U32 | Self::F32
        )
    }
}

/// Callable argument and result categories carried by a typed callable value.
///
/// A parameter or result that is itself a typed callable carries its own
/// signature in [`Self::param_sigs`] or [`Self::result_sigs`], so a
/// `callable(callable(<integer>) => <integer>) => <integer>` keeps the inner
/// signature rather than reading as a plain `<callable>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CallableSignature {
    /// Parameter value categories in call order.
    pub params: Vec<ValueKind>,
    /// Signatures of typed callable parameters, parallel to `params`;
    /// `None` where a parameter is not one.
    pub param_sigs: Vec<Option<CallableSignature>>,
    /// Ranges of `limited(<integer>, ...)` parameters, parallel to
    /// `params`; `None` where a parameter is not one.
    pub param_ranges: Vec<Option<IntRange>>,
    /// Result value categories in return order.
    pub results: Vec<ValueKind>,
    /// Signatures of typed callable results, parallel to `results`; `None`
    /// where a result is not one.
    pub result_sigs: Vec<Option<CallableSignature>>,
    /// Ranges of `limited(<integer>, ...)` results, parallel to `results`;
    /// `None` where a result is not one.
    pub result_ranges: Vec<Option<IntRange>>,
    /// `#key` parameters after `params`, in declaration order. A call
    /// through the value passes each as a boxed `<object>`, the
    /// keyword-absent marker ([`Intrinsic::KeywordAbsent`]) when it does not
    /// pass it, and the value's entry fills its default and checks its
    /// type.
    pub keywords: Vec<CallableKeyword>,
    /// Whether the last of `params` is a `#rest` parameter, a `<vector>`:
    /// a call passes the arguments after the required ones in a vector
    /// it makes, rather than one for each parameter.
    pub rest: bool,
}

/// How an [`Expr::CallableCall`] passes the value its arguments.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum CallArguments {
    /// One argument for each of the value's parameters, as its signature
    /// declares them, or for each the untyped call passes.
    #[default]
    Each,
    /// The value's signature takes `#rest`: the last argument is the
    /// `<vector>` of the arguments after the required ones, which the
    /// call made.
    Rest,
    /// `apply`'s: the one argument is a `<vector>` of every argument,
    /// however many the value takes.
    Spread,
}

/// One `#key` parameter of a [`CallableSignature`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CallableKeyword {
    /// The keyword, without its colon.
    pub name: String,
    /// The parameter's value category.
    pub kind: ValueKind,
}

impl CallableSignature {
    /// Returns a signature none of whose parameters or results carries a
    /// signature of its own.
    #[must_use]
    pub fn flat(params: Vec<ValueKind>, results: Vec<ValueKind>) -> Self {
        Self {
            param_sigs: vec![None; params.len()],
            param_ranges: vec![None; params.len()],
            result_sigs: vec![None; results.len()],
            result_ranges: vec![None; results.len()],
            params,
            results,
            keywords: Vec::new(),
            rest: false,
        }
    }

    /// The number of arguments a call must pass at least: every
    /// parameter's, or every one before the `#rest` parameter.
    #[must_use]
    pub fn required(&self) -> usize {
        self.params.len() - usize::from(self.rest)
    }

    /// Returns the signature of the zero-based parameter `index`, when it is
    /// a typed callable.
    #[must_use]
    pub fn param_sig(&self, index: usize) -> Option<&Self> {
        self.param_sigs.get(index).and_then(Option::as_ref)
    }

    /// Returns the signature of the zero-based result `index`, when it is a
    /// typed callable.
    #[must_use]
    pub fn result_sig(&self, index: usize) -> Option<&Self> {
        self.result_sigs.get(index).and_then(Option::as_ref)
    }
    /// Returns the range of the zero-based parameter `index`, when it is
    /// a limited integer.
    #[must_use]
    pub fn param_range(&self, index: usize) -> Option<IntRange> {
        self.param_ranges.get(index).copied().flatten()
    }

    /// Returns the range of the zero-based result `index`, when it is a
    /// limited integer.
    #[must_use]
    pub fn result_range(&self, index: usize) -> Option<IntRange> {
        self.result_ranges.get(index).copied().flatten()
    }

    fn param_value(&self, index: usize) -> SignatureValue<'_> {
        SignatureValue {
            kind: self.params.get(index).copied().unwrap_or(ValueKind::Error),
            signature: self.param_sig(index),
            range: self.param_range(index),
        }
    }

    fn result_value(&self, index: usize) -> SignatureValue<'_> {
        SignatureValue {
            kind: self.results.get(index).copied().unwrap_or(ValueKind::Error),
            signature: self.result_sig(index),
            range: self.result_range(index),
        }
    }
}

/// Registry of host-backed metaobjects supplied by the embedding Rust host.
///
/// This registry is intentionally structural and explicit. It does not inspect
/// Rust values. Later `facet` integration can populate this same registry.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HostMetaRegistry {
    classes: Vec<HostClass>,
    functions: Vec<HostFunction>,
}

impl HostMetaRegistry {
    /// Creates an empty host-backed metaobject registry.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            classes: Vec::new(),
            functions: Vec::new(),
        }
    }

    /// Adds a host-backed class declaration and returns its registry-local id.
    pub fn add_class(&mut self, class: HostClass) -> HostClassId {
        let id = HostClassId(u32::try_from(self.classes.len()).unwrap_or(u32::MAX));
        self.classes.push(class);
        id
    }

    /// Adds a host-backed function declaration and returns its registry-local id.
    pub fn add_function(&mut self, function: HostFunction) -> HostFunctionId {
        let id = HostFunctionId(u32::try_from(self.functions.len()).unwrap_or(u32::MAX));
        self.functions.push(function);
        id
    }

    /// Returns registered host-backed classes in registry order.
    #[must_use]
    pub fn classes(&self) -> &[HostClass] {
        &self.classes
    }

    /// Returns registered host-backed functions in registry order.
    #[must_use]
    pub fn functions(&self) -> &[HostFunction] {
        &self.functions
    }
}

/// Host-backed class declaration supplied by a Rust adapter.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostClass {
    /// Loko-visible class name, such as `<rust-circle>`.
    pub name: String,
    /// Host-backed slots in source-visible slot order.
    pub slots: Vec<HostSlot>,
}

impl HostClass {
    /// Creates an empty host-backed class declaration.
    #[must_use]
    pub fn new(name: &str) -> Self {
        Self {
            name: name.into(),
            slots: Vec::new(),
        }
    }

    /// Adds a read-only host-backed slot declaration.
    #[must_use]
    pub fn with_slot(mut self, slot: HostSlot) -> Self {
        self.slots.push(slot);
        self
    }
}

/// Host-backed read-only slot declaration supplied by a Rust adapter.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostSlot {
    /// Loko-visible slot/accessor name.
    pub name: String,
    /// Declared value category.
    pub kind: ValueKind,
    /// Human-readable type name used by dumps.
    pub type_name: String,
}

impl HostSlot {
    /// Creates a host-backed read-only slot declaration.
    #[must_use]
    pub fn new(name: &str, kind: ValueKind, type_name: &str) -> Self {
        Self {
            name: name.into(),
            kind,
            type_name: type_name.into(),
        }
    }
}

/// Host-backed function declaration supplied by a Rust adapter.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostFunction {
    /// Loko-visible function name.
    pub name: String,
    /// Declared parameter value categories.
    pub param_kinds: Vec<HostValueKind>,
    /// Declared result value category.
    pub result_kind: HostValueKind,
}

impl HostFunction {
    /// Creates a host-backed function declaration.
    #[must_use]
    pub fn new(name: &str, param_kinds: Vec<HostValueKind>, result_kind: HostValueKind) -> Self {
        Self {
            name: name.into(),
            param_kinds,
            result_kind,
        }
    }
}

/// Scalar value category that may cross a host-function boundary.
///
/// These categories deliberately contain no compiler-local class ids. The
/// compiler resolves [`Self::String`] to the active environment's built-in
/// `<string>` class while it constructs semantic IR.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostValueKind {
    /// Signed 64-bit integer.
    Integer,
    /// IEEE 754 binary64 float.
    Float,
    /// `<i32>` integer.
    I32,
    /// `<u32>` integer.
    U32,
    /// IEEE 754 binary32 float, `<single-float>`.
    SingleFloat,
    /// Boolean value.
    Boolean,
    /// Owned UTF-8 string value.
    String,
}

/// Resolved host-backed function in a semantic module.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedHostFunction {
    /// Registry-local function id.
    pub id: HostFunctionId,
    /// Loko-visible function name.
    pub name: String,
    /// Resolved parameter categories.
    pub param_kinds: Vec<ValueKind>,
    /// Resolved result category.
    pub result_kind: ValueKind,
}

/// Origin of a semantic class metaobject.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ClassOrigin {
    /// Built-in root class for every Interloko object.
    ObjectRoot,
    /// Class defined in Loko source.
    Native,
    /// Built-in value class supplied by the language kernel.
    BuiltinValue {
        /// Built-in value kind represented by this class.
        kind: BuiltinValueClass,
    },
    /// Condition class supplied by the language kernel, such as
    /// `<type-error>`. Its instances are native objects: programs make,
    /// signal, handle, and subclass it as they do a source class.
    Condition {
        /// The kernel condition class.
        class: ConditionClass,
    },
    /// Class declared by the host-backed metaobject registry.
    HostBacked {
        /// Registry-local host-backed class id.
        host_class: HostClassId,
    },
}

/// Origin of a semantic slot metaobject.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum SlotOrigin {
    /// Slot defined in Loko source.
    Native,
    /// Slot declared by the host-backed metaobject registry.
    HostBacked {
        /// Registry-local host-backed class id.
        host_class: HostClassId,
        /// Registry-local host-backed slot id.
        host_slot: HostSlotId,
    },
}

/// Slot allocation policy.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum SlotAllocation {
    /// Slot storage is allocated per constructed instance.
    Instance,
}

impl From<ast::SlotAllocation> for SlotAllocation {
    fn from(value: ast::SlotAllocation) -> Self {
        match value {
            ast::SlotAllocation::Instance => Self::Instance,
        }
    }
}

/// Slot mutability metadata.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum SlotMutability {
    /// Ordinary slot metadata. Slot writes are not implemented yet.
    Mutable,
    /// `constant slot` metadata. Values are set only during construction in
    /// this slice.
    Constant,
}

impl From<ast::SlotMutability> for SlotMutability {
    fn from(value: ast::SlotMutability) -> Self {
        match value {
            ast::SlotMutability::Mutable => Self::Mutable,
            ast::SlotMutability::Constant => Self::Constant,
        }
    }
}

/// Optional generic function parameter contract.
///
/// `None` preserves the legacy unannotated generic behavior; `Some(kind)` is an
/// explicit source contract.
pub type GenericParamKind = Option<ValueKind>;

/// One method specializer in parameter order.
///
/// `None` is reserved for invalid or legacy compatibility records. Source
/// `<object>` is represented by [`OBJECT_CLASS_ID`].
pub type MethodSpecializer = Option<ClassId>;

/// Origin of a semantic generic function metaobject.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum GenericFunctionOrigin {
    /// Generic declared directly in Loko source.
    Source,
    /// Compiler-synthesized generic for a writable native slot setter.
    SlotSetter {
        /// Class that introduced the writable slot.
        class: ClassId,
        /// Effective slot written by the setter method.
        slot: SlotId,
    },
    /// Built-in numeric operator dispatched on operands that are not
    /// statically numbers. Its methods come from [`crate::promotion`] and it
    /// is sealed: no method can be added on `<real>` operands.
    Numeric {
        /// Operator the generic implements.
        operator: promotion::NumericOperator,
    },
    /// Generic a slot's getter is, as in Dylan, whose methods read the slots
    /// of that name of the classes declaring one. It is sealed over those
    /// classes: a method for one of them or a subclass would override a
    /// slot's getter, which reads of a receiver of known class skip.
    SlotGetter {
        /// The generic, whose getter methods fix what it is sealed over.
        generic: GenericFunctionId,
    },
    /// Built-in generic a built-in function with several overloads is as
    /// a value, such as `sqrt` or `as-uppercase` (see the `built_in`
    /// module): one kernel method per overload, each the built-in's call of
    /// its parameters. It is sealed over its kernel methods' classes, so a
    /// program's method may join it for classes of its own.
    BuiltIn {
        /// The generic, whose kernel methods fix what it is sealed over.
        generic: GenericFunctionId,
    },
    /// Built-in open collection generic, `size`, `element`,
    /// `element-setter`, `add!` or `forward-iteration-protocol`, with the
    /// kernel's methods from [`BUILTIN_METHODS`] (or, for the protocol, the
    /// `iteration` module). It is sealed only over the kernel classes those
    /// methods specialize on.
    Collection {
        /// The generic.
        function: CollectionFunction,
    },
}

impl GenericFunctionOrigin {
    /// Returns whether methods can be added to the generic for `specializers`.
    ///
    /// A numeric generic is sealed over `<real>`: its methods for numbers
    /// are fixed by the promotion rules, so a method whose specializers all
    /// lie within `<real>` would override them and is refused.
    #[must_use]
    pub fn admits_method(self, module: &Module, specializers: &[MethodSpecializer]) -> bool {
        match self {
            Self::Source => true,
            Self::SlotSetter { .. } => false,
            Self::SlotGetter { generic } => module
                .slot_getter_overridden(generic, specializers)
                .is_none(),
            Self::BuiltIn { generic } => {
                // The kernel's classes are the built-in's own, which a call
                // runs inline where typing knows them, so only a class of
                // the program's may take a method.
                let kernel_only = module.specializes_on_kernel_classes(specializers);
                // A method whose specializers may all meet a kernel
                // method's would override it for those arguments.
                !kernel_only
                    && !module.methods.iter().any(|kernel| {
                        kernel.generic == generic
                            && kernel.origin == MethodOrigin::BuiltIn
                            && kernel.specializers.len() == specializers.len()
                            && kernel.specializers.iter().zip(specializers).all(
                                |(kernel, specializer)| match (kernel, specializer) {
                                    (Some(kernel), Some(class)) => {
                                        module.classes_may_overlap(*kernel, *class)
                                    }
                                    _ => true,
                                },
                            )
                    })
            }
            Self::Numeric { .. } => {
                let Some(real) = module.builtin_value_class(BuiltinValueClass::Real) else {
                    return false;
                };
                !specializers.iter().all(|specializer| {
                    specializer.is_some_and(|class| module.is_same_or_subclass(class, real))
                })
            }
            Self::Collection {
                function: CollectionFunction::ForwardIterationProtocol,
            } => {
                // Sealed over the kernel classes with methods of their own,
                // and over `<sequence>` itself: a program's sequence class
                // may replace the default for its own instances, but not
                // for every sequence.
                let collection = specializers.first().copied().flatten();
                let sequence = module.builtin_value_class(BuiltinValueClass::Sequence);
                collection != sequence
                    && !iteration::SEALED_ITERATION_CLASSES.iter().any(|kernel| {
                        module
                            .builtin_value_class(*kernel)
                            .zip(collection)
                            .is_some_and(|(kernel, class)| {
                                module.is_same_or_subclass(class, kernel)
                            })
                    })
            }
            Self::Collection { function } => {
                // A method on a kernel class the generic has a method for,
                // or on a subclass, would override the kernel's: one of
                // the rows, or one the kernel library writes.
                let collection = specializers
                    .get(function.collection_index())
                    .copied()
                    .flatten();
                let overrides = |kernel: ClassId| {
                    collection.is_some_and(|class| module.is_same_or_subclass(class, kernel))
                };
                !collection::builtin_methods(function).any(|method| {
                    module
                        .builtin_value_class(method.collection)
                        .is_some_and(overrides)
                }) && !module.methods.iter().any(|method| {
                    method.origin == (MethodOrigin::Collection { function })
                        && method
                            .specializers
                            .get(function.collection_index())
                            .copied()
                            .flatten()
                            .is_some_and(|kernel| kernel != OBJECT_CLASS_ID && overrides(kernel))
                })
            }
        }
    }
}

/// Semantic module with resolved nominal IDs and calls.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Module {
    /// Source file identity.
    pub source_file: SourceFileId,
    /// Nominal class definitions.
    pub classes: Vec<Class>,
    /// Generic function declarations.
    pub generics: Vec<GenericFunction>,
    /// Method definitions.
    pub methods: Vec<Method>,
    /// Direct function definitions.
    pub functions: Vec<Function>,
    /// Anonymous closure definitions.
    pub closures: Vec<Closure>,
    /// Immutable top-level constants.
    pub constants: Vec<Constant>,
    /// Host-backed functions made visible to this compilation.
    pub host_functions: Vec<ResolvedHostFunction>,
    /// The union types declarations name, by [`UnionId`]: each a
    /// [`TypeObject::Union`] or a [`TypeObject::Singleton`].
    pub unions: Vec<TypeObject>,
    /// Semantic diagnostics.
    pub diagnostics: Vec<Diagnostic>,
}

/// Static result of selecting a generic method for exact runtime classes.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum MethodSelection {
    /// No method is applicable.
    None,
    /// Exactly one most-specific method applies.
    Selected(MethodId),
    /// Multiple incomparable applicable methods remain.
    Ambiguous,
}

impl Module {
    /// The class whose slot's getter a method of `generic` specialized on
    /// `specializers` would override, when there is one: a getter takes one
    /// receiver, so a method of a one-parameter generic named for a slot,
    /// specialized on a class with that slot, declared or inherited, would
    /// take its receivers from the slot's getter, which a read of a
    /// receiver of known class skips. This holds whether the getter is the
    /// generic's method, as a slot's getter is of its own generic, or
    /// serves its class beside the generic, as a slot named for a kernel
    /// collection generic does.
    #[must_use]
    pub fn slot_getter_overridden(
        &self,
        generic: GenericFunctionId,
        specializers: &[MethodSpecializer],
    ) -> Option<ClassId> {
        let generic = self.generics.get(generic.0 as usize)?;
        if generic.arity.saturating_sub(generic.keywords.len()) != 1 {
            return None;
        }
        let class = specializers.first().copied().flatten()?;
        self.classes
            .get(class.0 as usize)?
            .effective_slots
            .iter()
            .find(|slot| slot.accessor.name == generic.name)
            .map(|slot| slot.source_class)
    }

    /// Whether every one of `specializers` is a class of the kernel's:
    /// `<object>` or a built-in value class.
    #[must_use]
    pub fn specializes_on_kernel_classes(&self, specializers: &[MethodSpecializer]) -> bool {
        specializers.iter().all(|specializer| {
            specializer.is_none_or(|class| {
                self.classes.get(class.0 as usize).is_none_or(|class| {
                    matches!(
                        class.origin,
                        ClassOrigin::ObjectRoot | ClassOrigin::BuiltinValue { .. }
                    )
                })
            })
        })
    }

    /// Returns the classes whose direct superclass is `class`, in class id
    /// order.
    #[must_use]
    pub fn direct_subclasses(&self, class: ClassId) -> Vec<ClassId> {
        self.classes
            .iter()
            .filter(|other| other.superclass == Some(class))
            .map(|other| other.id)
            .collect()
    }

    /// Returns true when `actual` is the same class as `expected` or inherits
    /// from it through Interloko's single nominal superclass chain.
    #[must_use]
    pub fn is_same_or_subclass(&self, actual: ClassId, expected: ClassId) -> bool {
        is_same_or_subclass_in_classes(&self.classes, actual, expected)
    }

    /// Returns the number of superclass edges from `actual` to `expected`.
    ///
    /// `Some(0)` means the classes are identical. Larger distances mean
    /// `actual` is a deeper subclass of `expected`. `None` means the classes
    /// are unrelated by the single-inheritance chain.
    #[must_use]
    pub fn inheritance_distance(&self, actual: ClassId, expected: ClassId) -> Option<usize> {
        inheritance_distance_in_classes(&self.classes, actual, expected)
    }

    /// Returns the depth of `class` in the nominal superclass tree.
    #[must_use]
    pub fn class_depth(&self, class: ClassId) -> usize {
        class_depth_in_classes(&self.classes, class)
    }

    /// Returns the superclass chain from `class` to the root.
    #[must_use]
    pub fn superclass_chain(&self, class: ClassId) -> Vec<ClassId> {
        superclass_chain_in_classes(&self.classes, class)
    }

    /// Returns true when two class specializers can describe at least one
    /// common runtime class in Interloko's current single-inheritance lattice.
    #[must_use]
    pub fn classes_may_overlap(&self, left: ClassId, right: ClassId) -> bool {
        self.is_same_or_subclass(left, right) || self.is_same_or_subclass(right, left)
    }

    /// Returns true when `method` is applicable to an exact runtime class tuple.
    #[must_use]
    pub fn method_applies_to_classes(&self, method: &Method, actuals: &[ClassId]) -> bool {
        method_applies_to_classes_in_classes(&self.classes, method, actuals)
    }

    /// Returns whether generic parameter `index` carries boxed `<object>`
    /// values, so integer and float arguments are boxed at calls and the
    /// dispatcher tests their classes. Otherwise an `<object>` or
    /// unannotated parameter carries raw runtime-object handles.
    #[must_use]
    pub fn generic_param_boxes_scalars(&self, generic: GenericFunctionId, index: usize) -> bool {
        self.generics
            .get(generic.0 as usize)
            .is_some_and(|generic| {
                let methods = self
                    .methods
                    .iter()
                    .map(|method| (method.generic, method.specializers.as_slice()));
                generic_param_boxes_scalars_in(&self.classes, methods, generic, index)
            })
    }

    /// Returns true when `left` is strictly more specific than `right`.
    #[must_use]
    pub fn method_more_specific(&self, left: &Method, right: &Method) -> bool {
        method_more_specific_in_classes(&self.classes, left, right)
    }

    /// Selects the unique most-specific method for an exact runtime class tuple.
    #[must_use]
    pub fn select_method_for_classes(
        &self,
        generic: GenericFunctionId,
        actuals: &[ClassId],
    ) -> MethodSelection {
        select_method_for_classes_in_methods(&self.classes, &self.methods, generic, actuals)
    }

    /// Returns the kernel condition class `condition`, which every module
    /// defines.
    #[must_use]
    pub fn condition_class(&self, condition: ConditionClass) -> Option<ClassId> {
        self.classes
            .iter()
            .find(|class| class.origin == ClassOrigin::Condition { class: condition })
            .map(|class| class.id)
    }

    /// Returns the class metaobject for a built-in value class, when this
    /// module's environment defines it.
    #[must_use]
    pub fn builtin_value_class(&self, kind: BuiltinValueClass) -> Option<ClassId> {
        self.classes
            .iter()
            .find(|class| class.origin == ClassOrigin::BuiltinValue { kind })
            .map(|class| class.id)
    }

    /// Returns the value category used for values whose runtime class is the
    /// built-in value class `class`.
    ///
    /// Returns `None` for `<object>`, source classes, and host-backed classes,
    /// whose values are categorized as [`ValueKind::Object`] or
    /// [`ValueKind::Any`] by context rather than by class.
    #[must_use]
    pub fn builtin_value_kind(&self, class: ClassId) -> Option<ValueKind> {
        match self.classes.get(class.0 as usize)?.origin {
            ClassOrigin::BuiltinValue {
                kind: BuiltinValueClass::String,
            } => Some(ValueKind::String(class)),
            ClassOrigin::BuiltinValue {
                kind: BuiltinValueClass::Symbol,
            } => Some(ValueKind::Symbol(class)),
            ClassOrigin::BuiltinValue {
                kind: BuiltinValueClass::Integer,
            } => Some(ValueKind::I64),
            ClassOrigin::BuiltinValue {
                kind: BuiltinValueClass::DoubleFloat,
            } => Some(ValueKind::F64),
            ClassOrigin::BuiltinValue {
                kind: BuiltinValueClass::SingleFloat,
            } => Some(ValueKind::F32),
            ClassOrigin::BuiltinValue {
                kind: BuiltinValueClass::Boolean,
            } => Some(ValueKind::Bool),
            ClassOrigin::BuiltinValue {
                kind: BuiltinValueClass::Character,
            } => Some(ValueKind::Char),
            ClassOrigin::BuiltinValue {
                kind: BuiltinValueClass::StringPosition,
            } => Some(ValueKind::Position),
            // A value declared `<function>` is any callable value.
            ClassOrigin::BuiltinValue {
                kind: BuiltinValueClass::Function,
            } => Some(ValueKind::Callable),
            // Abstract numeric classes have no single representation.
            ClassOrigin::BuiltinValue {
                kind:
                    BuiltinValueClass::Number
                    | BuiltinValueClass::Real
                    | BuiltinValueClass::Rational
                    | BuiltinValueClass::Float,
            } => None,
            ClassOrigin::BuiltinValue {
                kind: BuiltinValueClass::Vector,
            } => Some(ValueKind::Vector(class)),
            ClassOrigin::BuiltinValue {
                kind:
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
                    | BuiltinValueClass::EmptyList,
            } => Some(ValueKind::Object(class)),
            ClassOrigin::ObjectRoot
            | ClassOrigin::Native
            | ClassOrigin::Condition { .. }
            | ClassOrigin::HostBacked { .. } => None,
        }
    }

    /// Returns the nominal class that bounds every runtime value of `kind`.
    ///
    /// Returns `None` for [`ValueKind::Any`] (unbounded) and
    /// [`ValueKind::Error`]. Every callable is a `<function>`.
    #[must_use]
    pub fn value_kind_class(&self, kind: ValueKind) -> Option<ClassId> {
        match kind {
            ValueKind::Object(class)
            | ValueKind::String(class)
            | ValueKind::Symbol(class)
            | ValueKind::Vector(class) => Some(class),
            // `<i32>` and `<u32>` are limited `<integer>` types, not classes.
            ValueKind::I64 | ValueKind::I32 | ValueKind::U32 => {
                self.builtin_value_class(BuiltinValueClass::Integer)
            }
            ValueKind::F64 => self.builtin_value_class(BuiltinValueClass::DoubleFloat),
            ValueKind::F32 => self.builtin_value_class(BuiltinValueClass::SingleFloat),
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

    /// Returns the static type of every value `kind` can hold.
    ///
    /// A [`ValueKind`] is a representation: a register type plus boxing. This
    /// maps it to the set of values that representation carries, which the
    /// soft typing pass ([`crate::typing`]) then only ever narrows. Notes on
    /// the less obvious arms:
    ///
    /// - [`ValueKind::I64`] is `<integer>`, which is unbounded; the 64-bit
    ///   register is a limit of the current runtime, not of the type.
    /// - [`ValueKind::ClassObject`] is any `<class>`: `object-class` records
    ///   the static class bound of its operand there, not the runtime class,
    ///   so it does not name a singleton.
    /// - Every callable is [`Atom::Callable`], the `<function>` class,
    ///   whatever its signature: [`ValueKind::KnownCallable`] is too, even
    ///   when it names a generic function.
    /// - [`ValueKind::Error`] is [`Type::top`].
    #[must_use]
    pub fn kind_type(&self, kind: ValueKind) -> Type {
        kind_type_in(&self.classes, &self.unions, kind)
    }

    /// The type object of the union `id`, when this module has it.
    #[must_use]
    pub fn union_type_object(&self, id: UnionId) -> Option<&TypeObject> {
        self.unions.get(id.0 as usize)
    }

    /// The locals of `definition`'s own frame, indexed by [`LocalId`], and
    /// its parameters among them: a function's or a method's, or a constant
    /// initializer's, which has no parameters.
    #[must_use]
    pub fn definition_locals(&self, definition: DefinitionId) -> Option<(&[Local], &[LocalId])> {
        if let Some(function) = self
            .functions
            .iter()
            .find(|function| function.definition == definition)
        {
            return Some((&function.locals, &function.params));
        }
        if let Some(method) = self
            .methods
            .iter()
            .find(|method| method.definition == definition)
        {
            return Some((&method.locals, &method.params));
        }
        if let Some(constant) = self
            .constants
            .iter()
            .find(|constant| constant.definition == definition)
        {
            return Some((constant.locals.as_slice(), [].as_slice()));
        }
        self.slot_initializer(definition)
            .map(|initializer| (initializer.locals.as_slice(), [].as_slice()))
    }

    /// The default code of the slot `definition` names, when its default is
    /// more than a literal.
    #[must_use]
    pub fn slot_initializer(&self, definition: DefinitionId) -> Option<&SlotInitializer> {
        self.direct_slot(definition)?.1.initializer.as_ref()
    }

    /// The class that declares the slot `definition` names, and the slot.
    #[must_use]
    pub fn direct_slot(&self, definition: DefinitionId) -> Option<(&Class, &Slot)> {
        self.classes.iter().find_map(|class| {
            class
                .direct_slots
                .iter()
                .find(|slot| slot.definition == definition)
                .map(|slot| (class, slot))
        })
    }

    /// The source name of the slot default `definition` names,
    /// `<class>.slot`, when that slot's default runs code.
    #[must_use]
    pub fn slot_default_name(&self, definition: DefinitionId) -> Option<String> {
        let (class, slot) = self.direct_slot(definition)?;
        slot.initializer
            .as_ref()
            .map(|_| format!("{}.{}", class.name, slot.name))
    }

    /// Returns the type contract of the generic, method or function
    /// `definition` names, or `None` for any other definition.
    ///
    /// A contract is what code compiled against the definition relies on:
    /// the types lowering trusts at each call without checking them. It maps
    /// the value kinds this module resolved through [`Self::kind_type`]:
    ///
    /// - a generic's parameters are its declared types, `<object>` when
    ///   undeclared, and its results are its declared result types or, for
    ///   an open result, the kinds inferred from its methods, which every
    ///   send trusts;
    /// - a method's parameters are its specialized parameter kinds and its
    ///   results are its generic's: a method is only ever called by a send
    ///   or dispatcher of its generic, which trusts the generic's result
    ///   types, never the method's own narrower ones;
    /// - a function's parameters and results are its declared or inferred
    ///   kinds.
    ///
    /// A declared `limited(<integer>, ...)` parameter or result is recorded
    /// as its range, since callers check arguments against a parameter's
    /// range and rely on a result's.
    ///
    /// A callable value also records the signature its callers call it
    /// with: a declared `callable(...) => ...` type, or for a
    /// [`ValueKind::KnownCallable`], the known function's, generic's or
    /// accessor's own signature, expanded the same way.
    ///
    /// The contract never comes from a finer analysis of a body (such as
    /// [`crate::typing`]), so a body edit changes a contract only when it
    /// changes the kinds lowering trusts.
    #[must_use]
    pub fn contract(&self, definition: DefinitionId) -> Option<Contract> {
        if let Some(generic) = self
            .generics
            .iter()
            .find(|generic| generic.definition == definition)
        {
            return Some(self.generic_contract(generic));
        }
        if let Some(method) = self
            .methods
            .iter()
            .find(|method| method.definition == definition)
        {
            return Some(self.method_contract(method));
        }
        self.functions
            .iter()
            .find(|function| function.definition == definition)
            .map(|function| self.function_contract(function))
    }

    /// Returns `generic`'s contract; see [`Self::contract`].
    #[must_use]
    pub fn generic_contract(&self, generic: &GenericFunction) -> Contract {
        let mut outer = vec![Some(KnownCallable::GenericFunction(generic.id))];
        self.generic_signature(generic, &mut outer)
    }

    /// Returns `method`'s contract; see [`Self::contract`].
    #[must_use]
    pub fn method_contract(&self, method: &Method) -> Contract {
        let mut outer = vec![None];
        let params = method
            .params
            .iter()
            .map(|param| match method.locals.get(param.0 as usize) {
                Some(local) => self.value_contract(
                    local.kind,
                    local.callable_signature.as_ref(),
                    local.range,
                    &mut outer,
                ),
                None => Type::top().into(),
            })
            .collect();
        let results = match self.generics.get(method.generic.0 as usize) {
            Some(generic) => self.value_contracts(
                &generic.result_kinds,
                &generic.result_callable_sigs,
                &generic.result_ranges,
                &mut outer,
            ),
            None => self.value_contracts(&method.result_kinds, &[], &[], &mut outer),
        };
        Contract {
            params,
            results,
            rest: false,
        }
    }

    /// Returns `function`'s contract; see [`Self::contract`].
    #[must_use]
    pub fn function_contract(&self, function: &Function) -> Contract {
        let mut outer = vec![Some(KnownCallable::DirectFunction(function.id))];
        self.function_signature(function, &mut outer)
    }

    fn generic_signature(
        &self,
        generic: &GenericFunction,
        outer: &mut Vec<Option<KnownCallable>>,
    ) -> Contract {
        Contract {
            params: generic
                .param_kinds
                .iter()
                .enumerate()
                .map(|(index, kind)| {
                    kind.map_or_else(
                        || Type::top().into(),
                        |kind| {
                            let range = generic.param_ranges.get(index).copied().flatten();
                            self.value_contract(kind, None, range, outer)
                        },
                    )
                })
                .collect(),
            results: self.value_contracts(
                &generic.result_kinds,
                &generic.result_callable_sigs,
                &generic.result_ranges,
                outer,
            ),
            rest: false,
        }
    }

    fn function_signature(
        &self,
        function: &Function,
        outer: &mut Vec<Option<KnownCallable>>,
    ) -> Contract {
        Contract {
            params: self.value_contracts(
                &function.param_kinds,
                &function.param_callable_sigs,
                &function.param_ranges,
                outer,
            ),
            results: self.value_contracts(
                &function.result_kinds,
                &function.result_callable_sigs,
                &function.result_ranges,
                outer,
            ),
            rest: function.rest,
        }
    }

    fn value_contracts(
        &self,
        kinds: &[ValueKind],
        signatures: &[Option<CallableSignature>],
        ranges: &[Option<IntRange>],
        outer: &mut Vec<Option<KnownCallable>>,
    ) -> Vec<ValueContract> {
        kinds
            .iter()
            .enumerate()
            .map(|(index, kind)| {
                let signature = signatures.get(index).and_then(Option::as_ref);
                let range = ranges.get(index).copied().flatten();
                self.value_contract(*kind, signature, range, outer)
            })
            .collect()
    }

    /// What callers assume of one value of `kind`, called with `signature`
    /// when it is a typed callable, and within `range` when it is a limited
    /// integer. `outer` holds the signatures being expanded, innermost last,
    /// naming the known callable each belongs to.
    fn value_contract(
        &self,
        kind: ValueKind,
        signature: Option<&CallableSignature>,
        range: Option<IntRange>,
        outer: &mut Vec<Option<KnownCallable>>,
    ) -> ValueContract {
        let mut ty = self.kind_type(kind);
        if let Some(range) = range {
            ty = ty.meet(&Type::of(Atom::Integer(range), self), self);
        }
        // Applying a known callable trusts its own signature, whatever
        // signature the value also records.
        let signature = match (kind, signature) {
            (ValueKind::KnownCallable(callable), _) => {
                match outer.iter().rposition(|known| *known == Some(callable)) {
                    Some(index) => Some(CallableContract::Enclosing(outer.len() - 1 - index)),
                    None => {
                        outer.push(Some(callable));
                        let contract = self.known_callable_contract(callable, outer);
                        outer.pop();
                        contract.map(|contract| CallableContract::Signature(Box::new(contract)))
                    }
                }
            }
            (_, Some(signature)) => {
                outer.push(None);
                let contract = Contract {
                    params: self.value_contracts(
                        &signature.params,
                        &signature.param_sigs,
                        &signature.param_ranges,
                        outer,
                    ),
                    results: self.value_contracts(
                        &signature.results,
                        &signature.result_sigs,
                        &signature.result_ranges,
                        outer,
                    ),
                    rest: signature.rest,
                };
                outer.pop();
                Some(CallableContract::Signature(Box::new(contract)))
            }
            (_, None) => None,
        };
        ValueContract { ty, signature }
    }

    /// The signature a call of `callable` trusts, as sem resolves it when a
    /// value of [`ValueKind::KnownCallable`] is applied.
    fn known_callable_contract(
        &self,
        callable: KnownCallable,
        outer: &mut Vec<Option<KnownCallable>>,
    ) -> Option<Contract> {
        match callable {
            KnownCallable::DirectFunction(function) => self
                .functions
                .iter()
                .find(|candidate| candidate.id == function)
                .map(|function| self.function_signature(function, outer)),
            KnownCallable::GenericFunction(generic) => self
                .generics
                .get(generic.0 as usize)
                .map(|generic| self.generic_signature(generic, outer)),
        }
    }

    /// Returns the scalar value category of `expr`.
    ///
    /// This reads the categories semantic lowering already recorded on the
    /// expression tree (call result contracts, refined local kinds, cast
    /// targets) and does not re-check anything. An `if`, and a `block` with an
    /// exit, report the join of their arms: the arm category that holds the
    /// other's values. Expressions that produce zero or several values, and
    /// joins whose arms do not join, report [`ValueKind::Error`].
    #[must_use]
    pub fn expr_kind(&self, expr: &Expr) -> ValueKind {
        read_kind(expr, self.recorded_kind(expr))
    }

    /// The kind `expr` records, before [`Self::expr_kind`] reads a
    /// declaration's union as the boxed `<object>` it holds: the union
    /// itself for a read of a local, slot, constant or result declared one,
    /// whose every value was checked against it. Soft typing bounds the
    /// expression by it.
    #[must_use]
    pub fn recorded_kind(&self, expr: &Expr) -> ValueKind {
        match expr {
            Expr::ConstI64 { .. } | Expr::CheckRange { .. } => ValueKind::I64,
            Expr::ConstF64 { .. } => ValueKind::F64,
            Expr::ConstChar { .. } => ValueKind::Char,
            Expr::Const32 { value, .. } => number32_kind(*value),
            Expr::Binary { kind, .. } | Expr::Negate { kind, .. } => kind.value_kind(),
            Expr::Convert { to, .. } => to.value_kind(),
            Expr::FloatCall { builtin, args, .. } => {
                float_call_kind(*builtin, args, |arg| self.expr_kind(arg))
            }
            Expr::ConstBool { .. }
            | Expr::Compare { .. }
            | Expr::MixedCompare { .. }
            | Expr::ValueEqual { .. }
            | Expr::Identical { .. }
            | Expr::InstanceOf { .. }
            | Expr::InstanceOfLimited { .. } => ValueKind::Bool,
            Expr::StringLiteral { class, .. } => ValueKind::String(*class),
            Expr::SymbolLiteral { class, .. } => ValueKind::Symbol(*class),
            Expr::VectorLiteral { class, .. } => ValueKind::Vector(*class),
            Expr::Values { result_kinds, .. }
            | Expr::CallableCall { result_kinds, .. }
            | Expr::Signal { result_kinds, .. } => scalar_result_kind(result_kinds),
            Expr::Local { result_kind, .. }
            | Expr::Capture { result_kind, .. }
            | Expr::ConstantRef { result_kind, .. }
            | Expr::SlotDefault { result_kind, .. }
            | Expr::Closure { result_kind, .. }
            | Expr::IntrinsicCall { result_kind, .. }
            | Expr::HostCall { result_kind, .. }
            | Expr::AccessorCall { result_kind, .. }
            | Expr::SlotWrite { result_kind, .. }
            | Expr::AssignLocal { result_kind, .. }
            | Expr::AssignCapture { result_kind, .. } => *result_kind,
            Expr::Loop { .. } => scalar_result_kind(&[]),
            Expr::ClassObject { class, .. } | Expr::ClassOf { class, .. } => {
                ValueKind::ClassObject(*class)
            }
            Expr::TypeObject { class, .. } => ValueKind::Object(*class),
            Expr::KnownCallable { callable, .. } => ValueKind::KnownCallable(*callable),
            Expr::GenericFunctionObject { generic, .. } => {
                ValueKind::GenericFunctionObject(*generic)
            }
            Expr::DirectCall { function, .. } => self
                .functions
                .get(function.0 as usize)
                .map_or(ValueKind::Error, |function| {
                    scalar_result_kind(&function.result_kinds)
                }),
            Expr::GenericCall { generic, .. } => self
                .generics
                .get(generic.0 as usize)
                .map_or(ValueKind::Error, |generic| {
                    scalar_result_kind(&generic.result_kinds)
                }),
            Expr::Handle { restart, .. } => scalar_result_kind(&restart.result_kinds),
            Expr::Block { .. } => scalar_result_kind(&self.expr_kinds(expr)),
            Expr::Discard { .. } => ValueKind::Error,
            Expr::CheckUnion { union, .. } => ValueKind::Union(*union),
            Expr::Cast { class, .. } if *class == OBJECT_CLASS_ID => ValueKind::Any,
            Expr::Cast { class, .. } => self
                .builtin_value_kind(*class)
                .unwrap_or(ValueKind::Object(*class)),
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
                |expected, actual| self.kind_holds(expected, actual),
            ),
            Expr::Error { .. } => ValueKind::Error,
        }
    }

    /// Returns the value categories `expr` produces, in order.
    ///
    /// This is [`Module::expr_kind`] for expressions that may produce several
    /// values: `values(...)`, calls, `signal`, `handle`, and the `if` and
    /// `block` joins over them. A join whose arms do not join reports one
    /// [`ValueKind::Error`].
    #[must_use]
    pub fn expr_kinds(&self, expr: &Expr) -> Vec<ValueKind> {
        read_kinds(expr, self.recorded_kinds(expr))
    }

    /// The kinds `expr` records, before [`read_kind`].
    fn recorded_kinds(&self, expr: &Expr) -> Vec<ValueKind> {
        let join = |lhs: &[ValueKind], rhs: &[ValueKind]| {
            join_arm_kinds(&self.classes, lhs, rhs, |expected, actual| {
                self.kind_holds(expected, actual)
            })
            .unwrap_or_else(|| vec![ValueKind::Error])
        };
        match expr {
            Expr::Values { result_kinds, .. }
            | Expr::CallableCall { result_kinds, .. }
            | Expr::Signal { result_kinds, .. } => result_kinds.clone(),
            Expr::DirectCall { function, .. } => {
                self.functions.get(function.0 as usize).map_or_else(
                    || vec![ValueKind::Error],
                    |function| function.result_kinds.clone(),
                )
            }
            Expr::GenericCall { generic, .. } => self.generics.get(generic.0 as usize).map_or_else(
                || vec![ValueKind::Error],
                |generic| generic.result_kinds.clone(),
            ),
            Expr::Handle { restart, .. } => restart.result_kinds.clone(),
            Expr::Discard { .. } => Vec::new(),
            Expr::If {
                then_branch,
                else_branch,
                ..
            } => join(&self.expr_kinds(then_branch), &self.expr_kinds(else_branch)),
            Expr::Block {
                exit: Some(exit),
                body,
                ..
            } => join(&self.expr_kinds(&body.result), &exit.result_kinds),
            Expr::Block { body, .. } => self.expr_kinds(&body.result),
            Expr::Loop { .. } => Vec::new(),
            _ => vec![self.expr_kind(expr)],
        }
    }

    /// Returns whether values of category `actual` may flow where `expected`
    /// is required; the relation semantic checking used to build this module.
    fn kind_holds(&self, expected: ValueKind, actual: ValueKind) -> bool {
        if let ValueKind::Union(union) = expected {
            return union_holds(&self.classes, &self.unions, union, actual);
        }
        kind_holds(
            expected,
            actual,
            |class, ancestor| self.is_same_or_subclass(class, ancestor),
            |kind| self.value_kind_class(kind),
        )
    }
}

impl Block {
    /// An empty block standing in for one that is temporarily moved out.
    const fn placeholder() -> Self {
        Self {
            statements: Vec::new(),
            result: Expr::Error {
                span: Span { start: 0, end: 0 },
            },
            span: Span { start: 0, end: 0 },
        }
    }
}

/// Makes `block` produce no values, as a `=> ()` body does in Dylan: its
/// result expression still runs, for its effects, and what it produces is
/// discarded.
fn discard_results(block: &mut Block) {
    if matches!(&block.result, Expr::Values { values, .. } if values.is_empty()) {
        return;
    }
    let span = block.result.span();
    let result = core::mem::replace(
        &mut block.result,
        Expr::Values {
            values: Vec::new(),
            result_kinds: Vec::new(),
            span,
        },
    );
    block.statements.push(Statement::Expr(result));
}

/// Returns whether values of kinds `lhs` and `rhs` are held in the same
/// tape register type, so a callable signature may name either without
/// conversion: every class and metaobject shares the `object` type, and
/// every callable the closure type.
fn shares_register_type(lhs: ValueKind, rhs: ValueKind) -> bool {
    let object = |kind| {
        matches!(
            kind,
            ValueKind::String(_)
                | ValueKind::Symbol(_)
                | ValueKind::Vector(_)
                | ValueKind::Object(_)
                | ValueKind::ClassObject(_)
                | ValueKind::GenericFunctionObject(_)
                | ValueKind::MethodObject(_)
                | ValueKind::SlotDescriptorObject { .. }
        )
    };
    let callable = |kind| matches!(kind, ValueKind::Callable | ValueKind::KnownCallable(_));
    lhs == rhs
        || matches!(lhs, ValueKind::Error)
        || matches!(rhs, ValueKind::Error)
        || (object(lhs) && object(rhs))
        || (callable(lhs) && callable(rhs))
}

/// Returns the value category of a limited integer type.
const fn limited_integer_kind(limited: LimitedInteger) -> ValueKind {
    match limited {
        LimitedInteger::I32 => ValueKind::I32,
        LimitedInteger::U32 => ValueKind::U32,
    }
}

/// Returns the value category of a 32-bit constant.
const fn number32_kind(value: Number32) -> ValueKind {
    match value {
        Number32::I32(_) => ValueKind::I32,
        Number32::U32(_) => ValueKind::U32,
        Number32::F32(_) => ValueKind::F32,
    }
}

/// Gives an unsuffixed numeric literal the 32-bit type its context expects.
///
/// Literals are untyped until their context says otherwise: an integer
/// literal expected as an `<i32>` or `<u32>` becomes one when its value is a
/// member of that type, and a float literal expected as a `<single-float>`
/// becomes the nearest binary32 value unless that overflows. Anything else
/// is returned unchanged, so the ordinary type check still reports it.
fn adapt_literal(expr: Expr, expected: Option<&[ValueKind]>) -> Expr {
    let Some(&[expected]) = expected else {
        return expr;
    };
    let adapted = match (&expr, expected) {
        (Expr::ConstI64 { value, .. }, ValueKind::I32) => {
            i32::try_from(*value).ok().map(Number32::I32)
        }
        (Expr::ConstI64 { value, .. }, ValueKind::U32) => {
            u32::try_from(*value).ok().map(Number32::U32)
        }
        (Expr::ConstF64 { value, .. }, ValueKind::F32) => {
            // Narrowing rounds to nearest. Literal text is decimal, so this
            // can differ from rounding the text directly to binary32 only in
            // double-rounding corner cases, which an `f32` suffix avoids.
            let single = value.to_f64() as f32;
            single
                .is_finite()
                .then_some(Number32::F32(SingleFloatBits::from_f32(single)))
        }
        _ => None,
    };
    match adapted {
        Some(value) => Expr::Const32 {
            value,
            span: expr.span(),
        },
        None => expr,
    }
}

/// Adapts each literal argument to its parameter's expected kind; see
/// [`adapt_literal`].
fn adapt_literal_args<'a>(
    args: &mut [Expr],
    expected: impl IntoIterator<Item = Option<&'a ValueKind>>,
) {
    for (arg, expected) in args.iter_mut().zip(expected) {
        if let Some(expected) = expected {
            let literal = core::mem::replace(arg, Expr::Error { span: arg.span() });
            *arg = adapt_literal(literal, Some(core::slice::from_ref(expected)));
        }
    }
}

/// Builds the body of a numeric generic's method from the promotion rules,
/// so dispatched and statically typed operators compute the same thing.
fn numeric_method_body(
    operator: promotion::NumericOperator,
    operands: Vec<(NumericKind, Expr)>,
) -> Expr {
    let span = Span::default();
    let mut operands = operands.into_iter();
    let Some((lhs_kind, lhs)) = operands.next() else {
        return Expr::Error { span };
    };
    let Some((rhs_kind, rhs)) = operands.next() else {
        return negate_number(lhs, lhs_kind, span);
    };
    match operator {
        promotion::NumericOperator::Arithmetic(op) => {
            match promotion::arithmetic(op, lhs_kind, rhs_kind) {
                promotion::ArithmeticRule::Promote { kind } => Expr::Binary {
                    site: None,
                    op,
                    kind,
                    lhs: Box::new(promote_operand(lhs, lhs_kind, kind)),
                    rhs: Box::new(promote_operand(rhs, rhs_kind, kind)),
                    span,
                },
                promotion::ArithmeticRule::Undefined => Expr::Error { span },
            }
        }
        promotion::NumericOperator::Compare(op) => {
            compare_numbers(op, (lhs, lhs_kind), (rhs, rhs_kind), span)
        }
        promotion::NumericOperator::Negate => Expr::Error { span },
    }
}

/// Builds `-value` for an operand of kind `kind`, by [`promotion::negation`].
fn negate_number(value: Expr, kind: NumericKind, span: Span) -> Expr {
    let to = promotion::negation(kind);
    Expr::Negate {
        site: None,
        kind: to,
        value: Box::new(promote_operand(value, kind, to)),
        span,
    }
}

/// Builds a comparison of two numbers by [`promotion::comparison`].
fn compare_numbers(
    op: CompareOp,
    (lhs, lhs_kind): (Expr, NumericKind),
    (rhs, rhs_kind): (Expr, NumericKind),
    span: Span,
) -> Expr {
    match promotion::comparison(lhs_kind, rhs_kind) {
        promotion::ComparisonRule::Promote { kind } => Expr::Compare {
            op,
            kind,
            lhs: Box::new(promote_operand(lhs, lhs_kind, kind)),
            rhs: Box::new(promote_operand(rhs, rhs_kind, kind)),
            span,
        },
        promotion::ComparisonRule::ExactMixed => {
            // The float side widens to binary64 exactly; the integer side is
            // already an `<integer>`.
            let widen = |operand, kind: NumericKind| {
                if kind.is_float() {
                    (
                        promote_operand(operand, kind, NumericKind::Float),
                        NumericKind::Float,
                    )
                } else {
                    (operand, kind)
                }
            };
            let (lhs, lhs_kind) = widen(lhs, lhs_kind);
            let (rhs, _) = widen(rhs, rhs_kind);
            Expr::MixedCompare {
                op,
                lhs_kind,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
                span,
            }
        }
    }
}

/// Converts an operand of numeric kind `from` to the promoted kind `to`.
/// One clause's part of a `for` loop ([`Lowering::lower_for`]).
struct ForPlan {
    /// `#t` while the clause has another value.
    test: Expr,
    /// Hidden statements at the top of each iteration, such as reading the
    /// element, before the variables are bound.
    each: Vec<Statement>,
    /// The hidden local the variable is bound to each iteration.
    value: String,
    /// Whether the value is an `<object>` an annotated variable checks
    /// with `as`.
    checked: bool,
    /// Moves the clause's state on, after the body.
    step: Expr,
    /// The hidden local `step` assigns.
    state: LocalId,
}

impl ForPlan {
    /// A clause that could not be planned, for which a diagnostic was
    /// reported: it ends the loop at once.
    fn error(binding: &ast::LetBinding, span: Span) -> Self {
        Self {
            test: Expr::Error { span },
            each: Vec::new(),
            value: hidden_for_name(binding, "collection"),
            checked: false,
            step: Expr::Error { span },
            state: LocalId(u32::MAX),
        }
    }

    /// The value the clause binds `binding` to, as the body's first `let`
    /// writes it: the hidden local, cast to the variable's annotation when
    /// it is an `<object>` that needs checking.
    fn binding_value(
        &self,
        id: crate::identity::AstNodeId,
        binding: &ast::LetBinding,
    ) -> ast::Expr {
        let name = ast::Expr::Name {
            id,
            name: self.value.clone(),
            span: binding.span,
        };
        match (&binding.type_annotation, self.checked) {
            // A union is no type `as` converts to: the binding's
            // declaration checks each element as a `let` would.
            (
                Some(
                    ast::TypeExpr::Union { .. }
                    | ast::TypeExpr::FalseOr { .. }
                    | ast::TypeExpr::Singleton { .. },
                ),
                true,
            ) => name,
            (Some(target), true) => ast::Expr::Cast {
                id,
                target: target.clone(),
                value: Box::new(name),
                span: binding.span,
            },
            _ => name,
        }
    }
}

/// The name of one of a `for` loop's hidden locals, for the variable
/// `binding`. A `#` cannot appear in a source name, so no source can name
/// it.
fn hidden_for_name(binding: &ast::LetBinding, role: &str) -> String {
    format!("{}#for-{role}", binding.name)
}

/// A read of the hidden local `local`.
const fn hidden_local(local: LocalId, kind: ValueKind, span: Span) -> Expr {
    Expr::Local {
        local,
        result_kind: kind,
        callable_signature: None,
        span,
    }
}

/// The `let` binding the hidden local `local` to `value`.
fn hidden_let(local: LocalId, value: Expr, span: Span) -> Statement {
    Statement::Let(Let {
        local,
        locals: vec![local],
        value,
        span,
    })
}

/// `local := current + by`, for the `<integer>` hidden local `local`.
fn hidden_increment(local: LocalId, current: Expr, by: Expr, span: Span) -> Expr {
    Expr::AssignLocal {
        local,
        result_kind: ValueKind::I64,
        callable_signature: None,
        value: Box::new(Expr::Binary {
            site: None,
            op: BinaryOp::Add,
            kind: NumericKind::Integer,
            lhs: Box::new(current),
            rhs: Box::new(by),
            span,
        }),
        span,
    }
}

fn promote_operand(operand: Expr, from: NumericKind, to: NumericKind) -> Expr {
    if from == to || matches!(operand, Expr::Error { .. }) {
        return operand;
    }
    let span = operand.span();
    Expr::Convert {
        site: SiteId::PENDING,
        to,
        value: Box::new(operand),
        explicit: false,
        span,
    }
}

/// Nominal class definition.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Class {
    /// Class identifier.
    pub id: ClassId,
    /// Stable definition identity.
    pub definition: DefinitionId,
    /// Source name.
    pub name: String,
    /// Native or host-backed class origin.
    pub origin: ClassOrigin,
    /// Resolved direct superclass, or `None` for the `<object>` root/default.
    pub superclass: Option<ClassId>,
    /// Whether the class's direct subclasses are exactly those its source
    /// defines. Only source classes can be sealed; kernel and host classes
    /// are [`Sealing::Open`], and those that are closed are closed by
    /// origin instead ([`interloko_model::types::ClassHierarchy::is_closed`]).
    pub sealing: Sealing,
    /// Whether the class has no direct instances, so `make` cannot
    /// construct it.
    pub is_abstract: bool,
    /// Whether effective slot finalization completed for this class.
    pub finalized: bool,
    /// Direct source slot definitions.
    pub direct_slots: Vec<Slot>,
    /// Computed effective slots in deterministic instance-layout order.
    pub effective_slots: Vec<EffectiveSlot>,
    /// Computed initialization plan derived from finalized effective slots.
    pub initialization_plan: InitializationPlan,
    /// Source span.
    pub span: Span,
}

/// Slot definition.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Slot {
    /// Slot identifier within the owning class.
    pub id: SlotId,
    /// Stable definition identity.
    pub definition: DefinitionId,
    /// Slot name.
    pub name: String,
    /// Declared source type as source spells it, such as `<circle>`,
    /// `class <shape>` or `callable(<integer>) => <integer>`, with missing
    /// declarations normalized to `<object>`.
    pub type_name: String,
    /// Declared slot value category.
    pub kind: ValueKind,
    /// Declared signature when the slot holds a typed callable, which
    /// reads of the slot are called with and writes must satisfy.
    pub callable_signature: Option<CallableSignature>,
    /// Declared range when the slot holds a `limited(<integer>, ...)`,
    /// which every write checks and reads may assume.
    pub range: Option<IntRange>,
    /// Native or host-backed slot origin.
    pub origin: SlotOrigin,
    /// Getter accessor defined by this slot.
    pub accessor: Accessor,
    /// External construction keyword without the trailing colon.
    pub init_keyword: String,
    /// Whether the slot declared `required-init-keyword:`.
    pub required_init_keyword: bool,
    /// Optional default initializer used when construction omits this slot:
    /// what each `make` that takes the default evaluates. A default that is
    /// a literal is the literal; any other is an [`Expr::SlotDefault`] that
    /// runs [`Self::initializer`].
    pub init_value: Option<Expr>,
    /// The default's own code, when it is more than a literal: a frame of
    /// its own, evaluated afresh at each `make` that takes it.
    pub initializer: Option<SlotInitializer>,
    /// Allocation policy.
    pub allocation: SlotAllocation,
    /// Mutability metadata.
    pub mutability: SlotMutability,
    /// Source span.
    pub span: Span,
}

/// A slot default's code, run by each `make` that takes the default.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SlotInitializer {
    /// The default's value expression.
    pub value: Expr,
    /// Its own locals, indexed by [`LocalId`]: those its `let`s, loops,
    /// `block` exits and handlers bind.
    pub locals: Vec<Local>,
}

/// Computed slot definition after class finalization.
///
/// Direct [`Slot`] values are source facts. Effective slots are computed MOP
/// facts: inherited parent slots come first, followed by the class's own direct
/// slots. The `id` and `accessor.slot` fields are class-local layout positions;
/// `definition`, `source_class`, `source_slot`, and `accessor.definition`
/// preserve the original source slot/accessor identity.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EffectiveSlot {
    /// Layout slot identifier within the finalized class.
    pub id: SlotId,
    /// Stable identity of the original direct slot definition.
    pub definition: DefinitionId,
    /// Slot name.
    pub name: String,
    /// Declared source type as source spells it; see [`Slot::type_name`].
    pub type_name: String,
    /// Slot value category.
    pub kind: ValueKind,
    /// Declared signature when the slot holds a typed callable; see
    /// [`Slot::callable_signature`].
    pub callable_signature: Option<CallableSignature>,
    /// Declared range of a limited integer slot; see [`Slot::range`].
    pub range: Option<IntRange>,
    /// Native or host-backed slot origin.
    pub origin: SlotOrigin,
    /// Class that originally introduced this slot.
    pub source_class: ClassId,
    /// Direct slot id on `source_class`.
    pub source_slot: SlotId,
    /// Getter accessor for this effective slot on the finalized class.
    pub accessor: Accessor,
    /// External construction keyword without the trailing colon.
    pub init_keyword: String,
    /// Whether the original slot declared `required-init-keyword:`.
    pub required_init_keyword: bool,
    /// Optional default initializer used when construction omits this slot.
    pub init_value: Option<Expr>,
    /// Allocation policy.
    pub allocation: SlotAllocation,
    /// Mutability metadata.
    pub mutability: SlotMutability,
    /// Source span of the original direct slot.
    pub span: Span,
}

/// Computed class initialization plan.
///
/// This is a MOP fact derived from finalized effective slots. It describes the
/// slot initialization order and accepted construction keywords. User-defined
/// `initialize` methods are intentionally not part of this record yet.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InitializationPlan {
    /// Class initialized by this plan.
    pub class: ClassId,
    /// Slot initialization steps in deterministic layout order.
    pub steps: Vec<InitializationStep>,
}

impl Default for InitializationPlan {
    fn default() -> Self {
        Self {
            class: ClassId(u32::MAX),
            steps: Vec::new(),
        }
    }
}

/// One slot step in a class initialization plan.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InitializationStep {
    /// Slot filled by this step.
    pub slot: SlotId,
    /// Class that originally introduced this slot.
    pub source_class: ClassId,
    /// Direct slot id on `source_class`.
    pub source_slot: SlotId,
    /// External construction keyword without the trailing colon.
    pub init_keyword: String,
    /// Slot value category.
    pub kind: ValueKind,
    /// Declared source type name.
    pub type_name: String,
    /// Whether this step came from a parent effective slot.
    pub inherited: bool,
    /// Whether an explicit initializer is required when no default exists.
    pub required_init_keyword: bool,
    /// Whether this step has a default `init-value:`.
    pub has_default: bool,
}

/// Getter accessor defined by a slot declaration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Accessor {
    /// Stable accessor identity. This is the slot definition identity.
    pub definition: DefinitionId,
    /// Accessor call name.
    pub name: String,
    /// Owning class.
    pub class: ClassId,
    /// Slot read by this accessor.
    pub slot: SlotId,
    /// Accessor result category.
    pub result_kind: ValueKind,
}

/// Generic function declaration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GenericFunction {
    /// Generic function identifier.
    pub id: GenericFunctionId,
    /// Stable definition identity.
    pub definition: DefinitionId,
    /// Source name.
    pub name: String,
    /// Parameter names in source order.
    pub params: Vec<String>,
    /// Explicit parameter contracts in source order.
    pub param_kinds: Vec<GenericParamKind>,
    /// Ranges of `limited(<integer>, ...)` parameters, parallel to
    /// `param_kinds`; `None` where a parameter is not one. Every send checks
    /// its argument against the range, so methods may assume it.
    pub param_ranges: Vec<Option<IntRange>>,
    /// Arity.
    pub arity: usize,
    /// Zero-based parameter index used for nominal method dispatch.
    pub dispatch_param: usize,
    /// Zero-based parameter indexes considered by generic dispatch.
    pub dispatch_params: Vec<usize>,
    /// Result value categories in return order.
    pub result_kinds: Vec<ValueKind>,
    /// Typed callable signatures for callable results, when declared.
    pub result_callable_sigs: Vec<Option<CallableSignature>>,
    /// Ranges of `limited(<integer>, ...)` results, parallel to
    /// `result_kinds`; every method checks its result against them.
    pub result_ranges: Vec<Option<IntRange>>,
    /// Explicit declared result categories, when present. `None` means the
    /// source declaration has an open result contract and the concrete result
    /// categories are inferred for lowering.
    pub return_annotation: Option<Vec<ValueKind>>,
    /// Source span.
    pub span: Span,
    /// Source or synthesized origin.
    pub origin: GenericFunctionOrigin,
    /// Whether the generic's methods are exactly those its source defines,
    /// so no session mutation or installed code may add one. Built-in
    /// generics are [`Sealing::Open`]; what they admit is
    /// [`GenericFunctionOrigin::admits_method`]'s.
    pub sealing: Sealing,
    /// `define strict generic`: every method of the generic is held to
    /// strict typing. Built-in generics are never strict.
    pub strict: bool,
    /// The `#key` parameters, the last of `params`, in declaration order;
    /// dispatch looks only at the parameters before them.
    pub keywords: Vec<KeywordParam>,
}

/// Origin of a semantic method metaobject.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum MethodOrigin {
    /// Method declared directly in Loko source.
    Source,
    /// Compiler-synthesized method for a writable native slot setter.
    SlotSetter {
        /// Class that introduced the writable slot.
        class: ClassId,
        /// Effective slot written by the setter method.
        slot: SlotId,
    },
    /// Compiler-generated method of a built-in numeric generic, from the
    /// rules in [`crate::promotion`].
    Numeric {
        /// Operator the method implements.
        operator: promotion::NumericOperator,
    },
    /// Kernel method of a built-in generic a built-in function with
    /// several overloads is: one overload's call of its parameters.
    BuiltIn,
    /// Compiler-synthesized getter method of a slot: a read of the slot.
    SlotGetter {
        /// Class that declared the slot.
        class: ClassId,
        /// Effective slot the method reads.
        slot: SlotId,
    },
    /// Kernel method of a built-in collection generic, from
    /// [`BUILTIN_METHODS`]. Its body is the row's operation on its
    /// parameters.
    Collection {
        /// The generic.
        function: CollectionFunction,
    },
    /// Method inserted into the running session by an EOP mutation, identified
    /// by a per-session monotonic mutation sequence number. The sequence is
    /// stable for the lifetime of the session and lets workbench records
    /// distinguish multiple mutations without relying on wall-clock time.
    Session {
        /// Per-session mutation sequence number assigned when the method was
        /// inserted.
        sequence: u32,
    },
}

/// Method definition specialized on one generic parameter vector.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Method {
    /// Method identifier.
    pub id: MethodId,
    /// Stable definition identity.
    pub definition: DefinitionId,
    /// Implemented generic function.
    pub generic: GenericFunctionId,
    /// Specialized class for the first argument, retained as a compatibility
    /// mirror for older inspection paths.
    pub specializer: ClassId,
    /// Specialized classes in call order. Source `<object>` is represented by
    /// [`OBJECT_CLASS_ID`]; `None` is reserved for invalid compatibility
    /// records.
    pub specializers: Vec<MethodSpecializer>,
    /// Dispatch parameter local, retained as a compatibility mirror for older
    /// single-dispatch paths.
    pub param: LocalId,
    /// Parameter local IDs in call order.
    pub params: Vec<LocalId>,
    /// Local table.
    pub locals: Vec<Local>,
    /// Method body.
    pub body: Block,
    /// Result value categories in return order.
    pub result_kinds: Vec<ValueKind>,
    /// Ranges the body checks its results against, parallel to
    /// `result_kinds`: the method's own `limited(<integer>, ...)` result
    /// types, or else its generic's.
    pub result_ranges: Vec<Option<IntRange>>,
    /// Explicit declared result categories, when present. `None` means the
    /// source declaration has an open result contract and the concrete result
    /// categories are inferred for lowering.
    pub return_annotation: Option<Vec<ValueKind>>,
    /// Source span.
    pub span: Span,
    /// Source or synthesized origin.
    pub origin: MethodOrigin,
    /// `define strict method`: typing must prove the checks the compiler
    /// inserts into the body (see [`crate::typing`]). A method of a strict
    /// generic is held to strict typing too; see
    /// [`crate::typing::strictness`].
    pub strict: bool,
}

/// Semantic function body and local table.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Function {
    /// Function identifier.
    pub id: FunctionId,
    /// Stable definition identity.
    pub definition: DefinitionId,
    /// Function name.
    pub name: String,
    /// Parameter local IDs in source order.
    pub params: Vec<LocalId>,
    /// Resolved parameter value categories in source order.
    pub param_kinds: Vec<ValueKind>,
    /// Typed callable signatures for callable parameters, when declared.
    pub param_callable_sigs: Vec<Option<CallableSignature>>,
    /// Ranges of `limited(<integer>, ...)` parameters, parallel to
    /// `param_kinds`. Every direct call checks its argument against the
    /// range, and an indirect entry checks what it is passed, so the body
    /// may assume it.
    pub param_ranges: Vec<Option<IntRange>>,
    /// Local table containing parameters followed by `let` bindings.
    pub locals: Vec<Local>,
    /// Function body.
    pub body: Block,
    /// Result value categories in return order.
    pub result_kinds: Vec<ValueKind>,
    /// Typed callable signatures for callable results, when declared.
    pub result_callable_sigs: Vec<Option<CallableSignature>>,
    /// Ranges of `limited(<integer>, ...)` results, parallel to
    /// `result_kinds`; the body checks its results against them, so
    /// callers may assume them.
    pub result_ranges: Vec<Option<IntRange>>,
    /// Explicit declared result categories, when present. `None` means the
    /// source declaration has an open result contract and the concrete result
    /// categories are inferred for lowering.
    pub return_annotation: Option<Vec<ValueKind>>,
    /// Checks the function's indirect entry makes, when the function is
    /// used as a value; empty otherwise. Direct calls trust its contract.
    pub entry_checks: Vec<EntryCheck>,
    /// The `#key` parameters, the last of `params`, in declaration order.
    pub keywords: Vec<KeywordParam>,
    /// Whether the last of `params` is Dylan's `#rest` parameter, a
    /// `<vector>` of the arguments after the required ones. A direct call
    /// makes the vector; a call through the function's value passes its
    /// boxed entry every argument in one.
    pub rest: bool,
    /// `define strict function`: typing must prove the checks the compiler
    /// inserts into the body (see [`crate::typing`]).
    pub strict: bool,
    /// Whether the kernel made the function, the value a built-in such as
    /// `digit?` is, rather than the program defining it.
    pub kernel: bool,
    /// Source span.
    pub span: Span,
}

/// One `#key` parameter of a function or generic, which follows its
/// required parameters.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KeywordParam {
    /// The keyword, without its colon.
    pub name: String,
    /// What a call that does not pass the keyword gets: the result of the
    /// owner's default function for it, or `$unsupplied`.
    pub default: Option<FunctionId>,
}

/// A check a callable's indirect entry makes on one parameter before its
/// body relies on the parameter's declared type.
///
/// A callable value has two entries. Its typed entry takes the arguments
/// at its own signature's register types; static typing, and the adapter
/// an untyped callable gets where it enters typed code, let a caller of a
/// known signature call it directly, and an untyped caller calls it when
/// its own call has the same shape. That entry checks what a register type
/// does not establish: an instance of a class, a class object naming it or
/// a subclass, or an `<integer>` in a `limited(<integer>, ...)` range.
/// Every other untyped call goes through the boxed entry, under the boxed
/// callable ABI, where each argument arrives as a boxed `<object>`, so it
/// also checks a number or boolean of the parameter's kind
/// ([`EntryTarget::Unbox`]); lowering unboxes a callable parameter's
/// `<function>` itself. Only an `<object>` parameter takes the box as it
/// is.
///
/// Each check is a site of the definition whose sites number its body,
/// after the body's own, so soft typing classifies it like any cast.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct EntryCheck {
    /// The checked parameter.
    pub param: LocalId,
    /// What the parameter's value must be.
    pub target: EntryTarget,
    /// The check site.
    pub site: SiteId,
}

/// What an [`EntryCheck`] establishes about its parameter.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum EntryTarget {
    /// An instance of the class or a subclass.
    Instance(ClassId),
    /// A class object naming the class or a subclass.
    ClassObject(ClassId),
    /// An `<integer>` in the range.
    Range(IntRange),
    /// A number, boolean or character of the kind: an `<integer>`,
    /// `<i32>`, `<u32>`, `<double-float>`, `<single-float>`, `<boolean>` or
    /// `<character>`, unboxed from the boxed `<object>` an untyped caller
    /// passed to the boxed entry; the typed entry's register type
    /// establishes it, except a character's, which only the unboxing does.
    /// An `<i32>` or `<u32>` is an `<integer>` in its range.
    Unbox(ValueKind),
    /// One of a union's values: its register type is a boxed `<object>`,
    /// so the body checks it on entry ([`Expr::CheckUnion`]).
    Union(UnionId),
}

impl EntryTarget {
    /// The check a parameter of `kind` needs at an indirect entry, if any; a
    /// limited integer's is [`Self::Range`] instead.
    #[must_use]
    pub fn for_kind(kind: ValueKind) -> Option<Self> {
        match kind {
            ValueKind::Object(class)
            | ValueKind::String(class)
            | ValueKind::Symbol(class)
            | ValueKind::Vector(class)
                if class != OBJECT_CLASS_ID =>
            {
                Some(Self::Instance(class))
            }
            ValueKind::ClassObject(class) => Some(Self::ClassObject(class)),
            ValueKind::I64
            | ValueKind::F64
            | ValueKind::I32
            | ValueKind::U32
            | ValueKind::F32
            | ValueKind::Bool
            | ValueKind::Char
            | ValueKind::Position => Some(Self::Unbox(kind)),
            ValueKind::Union(union) => Some(Self::Union(union)),
            _ => None,
        }
    }

    /// The check a restart guard's parameter needs: the handler search
    /// calls a guard with the condition in its own register type, so only
    /// a class is checked.
    #[must_use]
    pub fn for_guard_kind(kind: ValueKind) -> Option<Self> {
        match Self::for_kind(kind) {
            Some(Self::Unbox(_)) => None,
            target => target,
        }
    }
}

/// Semantic anonymous function body and closure capture table.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Closure {
    /// Closure identifier.
    pub id: ClosureId,
    /// Parameter local IDs in source order.
    pub params: Vec<LocalId>,
    /// Resolved parameter value categories in source order.
    pub param_kinds: Vec<ValueKind>,
    /// Typed callable signatures for callable parameters, when declared.
    pub param_callable_sigs: Vec<Option<CallableSignature>>,
    /// Ranges of `limited(<integer>, ...)` parameters, parallel to
    /// `param_kinds`; the closure's entry checks them.
    pub param_ranges: Vec<Option<IntRange>>,
    /// Captures read from the closure environment.
    pub captures: Vec<Capture>,
    /// Local table containing parameters followed by `let` bindings.
    pub locals: Vec<Local>,
    /// Closure body.
    pub body: Block,
    /// Result value categories in return order.
    pub result_kinds: Vec<ValueKind>,
    /// Typed callable signatures for callable results, when declared.
    pub result_callable_sigs: Vec<Option<CallableSignature>>,
    /// Ranges of `limited(<integer>, ...)` results, parallel to
    /// `result_kinds`; the body checks its results against them.
    pub result_ranges: Vec<Option<IntRange>>,
    /// Explicit declared result categories, when present. `None` means the
    /// source declaration has an open result contract and the concrete result
    /// categories are inferred for lowering.
    pub return_annotation: Option<Vec<ValueKind>>,
    /// Checks the closure's entry makes; a closure is only ever entered
    /// indirectly. Its sites belong to the body that creates it.
    pub entry_checks: Vec<EntryCheck>,
    /// Whether the last of `params` is Dylan's `#rest` parameter, a
    /// `<vector>` of the arguments after the required ones.
    pub rest: bool,
    /// Whether this is a `handle` clause's restart guard, which the handler
    /// search calls with the condition at the clause's class and which never
    /// becomes a callable value. Every other closure is a callable value,
    /// with a typed entry and a boxed one ([`EntryCheck`]).
    pub restart_guard: bool,
    /// The callable signature expected where the closure is written, when
    /// it took types from it; see [`ExpectedSignature`].
    pub expected: Option<ExpectedSignature>,
    /// Source span.
    pub span: Span,
}

/// The callable signature expected where an anonymous method is written,
/// and what the method takes from it.
///
/// A method passed as an argument for a typed callable parameter or
/// keyword, given as a typed callable slot's value, bound to a typed
/// callable `let` or constant, assigned to a typed callable binding, or
/// returned as a typed callable result is typed bidirectionally: each
/// parameter it writes no type for takes the expected parameter's, and if
/// it writes no result types its results are the expected ones, so a body
/// returning more values keeps the first. A type it does write stays, and
/// one that does not fit the expected signature is an error. A method whose
/// arity differs from the signature's, or that is expected to take
/// keywords, takes nothing from it.
///
/// What a method takes is checked as if written: its entry checks the
/// parameters ([`EntryCheck`]) and its body the results, so typing may rely
/// on them, citing the signature
/// ([`crate::typing::ReasonKind::Expected`]).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExpectedSignature {
    /// The signature expected where the method is written.
    pub signature: CallableSignature,
    /// Whether each parameter, in order, takes its type from
    /// [`Self::signature`] because it writes none.
    pub params: Vec<bool>,
    /// Whether the results are [`Self::signature`]'s because the method
    /// writes no result types.
    pub results: bool,
}

impl ExpectedSignature {
    /// Whether anything is taken from the signature.
    #[must_use]
    pub fn takes_anything(&self) -> bool {
        self.results || self.params.iter().any(|taken| *taken)
    }
}

/// One source local captured by an anonymous function.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Capture {
    /// Capture identifier within the closure.
    pub id: CaptureId,
    /// Local in the enclosing function or closure context.
    pub source: LocalId,
    /// Captured local name.
    pub name: String,
    /// Captured value category.
    pub kind: ValueKind,
    /// Typed callable signature when the capture is a typed callable value.
    pub callable_signature: Option<CallableSignature>,
    /// The captured local's declared range; see [`Local::range`].
    pub range: Option<IntRange>,
    /// Whether the captured local is [shared](Local::shared): the capture
    /// holds its cell, which the closure reads and may assign, rather than
    /// a copy of its value.
    pub shared: bool,
    /// Source span of the captured binding.
    pub span: Span,
}

/// Immutable top-level constant value.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Constant {
    /// Constant identifier.
    pub id: ConstantId,
    /// Stable definition identity.
    pub definition: DefinitionId,
    /// Constant name.
    pub name: String,
    /// Lowered initializer expression.
    pub value: Expr,
    /// The initializer's own locals, indexed by [`LocalId`]: those its
    /// `let`s, `block` exits and handlers bind. The initializer is a frame
    /// of its own, as a function body is, wherever it is evaluated.
    pub locals: Vec<Local>,
    /// Result value category.
    pub result_kind: ValueKind,
    /// Typed callable signature when the constant is a typed callable value.
    pub callable_signature: Option<CallableSignature>,
    /// `define strict constant`: typing must prove the checks the compiler
    /// inserts into the initializer (see [`crate::typing`]).
    pub strict: bool,
    /// Source span.
    pub span: Span,
}

/// Semantic local binding.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Local {
    /// Local identifier.
    pub id: LocalId,
    /// Stable definition identity.
    pub definition: DefinitionId,
    /// Local name.
    pub name: String,
    /// Value category.
    pub kind: ValueKind,
    /// Typed callable signature when this local is a typed callable value.
    pub callable_signature: Option<CallableSignature>,
    /// Declared range when this local is a `limited(<integer>, ...)`: every
    /// value bound to it was checked against the range, so reads may assume
    /// it. For a parameter, callers check their arguments, and an indirect
    /// entry checks what it is passed.
    pub range: Option<IntRange>,
    /// Whether some `:=` assigns this local after its binding. An assigned
    /// local holds different values over its lifetime; only a `let` local
    /// or a parameter may be assigned.
    pub assigned: bool,
    /// Whether this `let` local or parameter lives in a shared cell: one
    /// that is assigned and that a closure refers to, so the frame and
    /// every closure capturing it read and write the one cell. A parameter
    /// moves into its cell on entry. Decided by name
    /// for the whole definition ([`ast::shared_local_names`]).
    pub shared: bool,
    /// Source span of the binding name.
    pub span: Span,
}

/// Semantic function or method body.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Block {
    /// `let` bindings and expressions evaluated for effect, in order.
    pub statements: Vec<Statement>,
    /// Final result expression.
    pub result: Expr,
    /// Source span.
    pub span: Span,
}

impl Block {
    /// The body's `let` bindings, in order.
    pub fn lets(&self) -> impl Iterator<Item = &Let> {
        self.statements
            .iter()
            .filter_map(|statement| match statement {
                Statement::Let(binding) => Some(binding),
                Statement::Expr(_) => None,
            })
    }

    /// Visits the expressions this body evaluates directly, in order: each
    /// statement's, then the result.
    pub fn for_each_expr<'e>(&'e self, mut visit: impl FnMut(&'e Expr)) {
        for statement in &self.statements {
            match statement {
                Statement::Let(binding) => visit(&binding.value),
                Statement::Expr(expr) => visit(expr),
            }
        }
        visit(&self.result);
    }

    /// The locals an assignment in this body assigns; see
    /// [`Expr::assigned_locals`].
    #[must_use]
    pub fn assigned_locals(&self) -> Vec<LocalId> {
        let mut out = Vec::new();
        self.for_each_expr(|expr| expr.collect_assigned(&mut out));
        out
    }
}

/// One statement of a semantic body, before its result expression.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Statement {
    /// A `let` binding.
    Let(Let),
    /// An expression evaluated for its effects; its values are discarded.
    Expr(Expr),
}

/// When a conditional loop runs its body.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum LoopKind {
    /// `while`: the body runs while the test is `#t`.
    While,
    /// `until`: the body runs until the test is `#t`.
    Until,
}

impl LoopKind {
    /// The test outcome that runs the body once more.
    #[must_use]
    pub const fn continues_on(self) -> bool {
        matches!(self, Self::While)
    }
}

impl From<ast::LoopKind> for LoopKind {
    fn from(value: ast::LoopKind) -> Self {
        match value {
            ast::LoopKind::While => Self::While,
            ast::LoopKind::Until => Self::Until,
        }
    }
}

/// Semantic `let` binding.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Let {
    /// Newly introduced local.
    pub local: LocalId,
    /// Newly introduced locals in binding order.
    pub locals: Vec<LocalId>,
    /// Bound expression.
    pub value: Expr,
    /// Source span.
    pub span: Span,
}

/// Local true-branch refinement produced by an `instance?` condition.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct Refinement {
    /// Refined local.
    pub local: LocalId,
    /// Narrowed local kind in the true branch: an object class, or the
    /// unboxed scalar kind of a boxed `<object>` that passed a numeric test.
    pub kind: ValueKind,
}

/// Object field initializer resolved to a slot ID.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FieldInit {
    /// Resolved slot.
    pub slot: SlotId,
    /// Field value.
    pub value: Expr,
    /// Source of this field value.
    pub source: FieldInitSource,
    /// Source span.
    pub span: Span,
}

/// Source for one planned object field value.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum FieldInitSource {
    /// The value came from an explicit `make` keyword argument.
    Explicit,
    /// The value came from the slot's default `init-value:`.
    Default,
}

/// One class a [`Expr::MakeRuntimeClass`] may allocate, with its plan.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MakeCandidate {
    /// Candidate class: the bound or one of its native subclasses.
    pub class: ClassId,
    /// Default initializers, in initialization-plan order, for the slots no
    /// explicit init argument fills.
    pub defaults: Vec<FieldInit>,
    /// The first init keyword this class requires that the call does not
    /// pass. Such a class cannot be made here, so choosing it traps.
    pub missing_keyword: Option<String>,
}

/// Explicit keyword argument supplied to `make`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InitArg {
    /// Keyword without the trailing colon.
    pub keyword: String,
    /// Resolved slot receiving this argument.
    pub slot: SlotId,
    /// Argument value.
    pub value: Expr,
    /// Source span.
    pub span: Span,
}

/// Semantic binary operator.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum BinaryOp {
    /// Addition.
    Add,
    /// Subtraction.
    Sub,
    /// Multiplication.
    Mul,
    /// Division. Defined for floats only; integer division has no `/`.
    Div,
    /// `+%`: addition modulo 2^32, defined only on two operands of one
    /// fixed-width type.
    WrappingAdd,
    /// `-%`: subtraction modulo 2^32, like [`Self::WrappingAdd`].
    WrappingSub,
    /// `*%`: multiplication modulo 2^32, like [`Self::WrappingAdd`].
    WrappingMul,
    /// `x ^ n`: exponentiation. Exact on integers, for a non-negative
    /// exponent; floats compute `pow`.
    Pow,
    /// `logand(x, y)`: bitwise and, exact on integers of any type.
    LogAnd,
    /// `logior(x, y)`: bitwise inclusive or, exact on integers of any type.
    LogIor,
    /// `logxor(x, y)`: bitwise exclusive or, exact on integers of any type.
    LogXor,
    /// `shift-left(x, n)`: shifts a fixed-width `x` left by `n` in 0..=31,
    /// discarding the bits shifted out.
    ShiftLeft,
    /// `shift-right(x, n)`: shifts a fixed-width `x` right by `n` in
    /// 0..=31: arithmetic for `<i32>`, logical for `<u32>`, so both round
    /// toward negative infinity.
    ShiftRight,
}

impl BinaryOp {
    /// Returns whether this is an explicit wrapping (modular) operator.
    #[must_use]
    pub const fn is_wrapping(self) -> bool {
        matches!(
            self,
            Self::WrappingAdd | Self::WrappingSub | Self::WrappingMul
        )
    }

    /// Returns whether this is a bitwise function on integers.
    #[must_use]
    pub const fn is_bitwise(self) -> bool {
        matches!(
            self,
            Self::LogAnd | Self::LogIor | Self::LogXor | Self::ShiftLeft | Self::ShiftRight
        )
    }

    /// Returns whether this is a bit shift.
    #[must_use]
    pub const fn is_shift(self) -> bool {
        matches!(self, Self::ShiftLeft | Self::ShiftRight)
    }

    /// Returns the bitwise function called `name`, if any. Like the float
    /// library, these resolve after every user definition of the name.
    #[must_use]
    pub fn bitwise_function(name: &str) -> Option<Self> {
        Some(match name {
            "logand" => Self::LogAnd,
            "logior" => Self::LogIor,
            "logxor" => Self::LogXor,
            "shift-left" => Self::ShiftLeft,
            "shift-right" => Self::ShiftRight,
            _ => return None,
        })
    }

    /// Returns the operator's source spelling.
    #[must_use]
    pub const fn symbol(self) -> &'static str {
        match self {
            Self::Add => "+",
            Self::Sub => "-",
            Self::Mul => "*",
            Self::Div => "/",
            Self::WrappingAdd => "+%",
            Self::WrappingSub => "-%",
            Self::WrappingMul => "*%",
            Self::Pow => "^",
            Self::LogAnd => "logand",
            Self::LogIor => "logior",
            Self::LogXor => "logxor",
            Self::ShiftLeft => "shift-left",
            Self::ShiftRight => "shift-right",
        }
    }
}

impl From<ast::BinaryOp> for BinaryOp {
    fn from(value: ast::BinaryOp) -> Self {
        match value {
            ast::BinaryOp::Add => Self::Add,
            ast::BinaryOp::Sub => Self::Sub,
            ast::BinaryOp::Mul => Self::Mul,
            ast::BinaryOp::Div => Self::Div,
            ast::BinaryOp::WrappingAdd => Self::WrappingAdd,
            ast::BinaryOp::WrappingSub => Self::WrappingSub,
            ast::BinaryOp::WrappingMul => Self::WrappingMul,
            ast::BinaryOp::Pow => Self::Pow,
        }
    }
}

/// Unboxed numeric category of a primitive arithmetic or ordering operation.
///
/// Mixed operands are promoted by the rules in [`crate::promotion`] before
/// they reach a primitive operation, so both operands of an [`Expr::Binary`]
/// or [`Expr::Compare`] share one kind.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum NumericKind {
    /// Signed 64-bit integers, source `<integer>`.
    Integer,
    /// IEEE 754 binary64 floats, source `<double-float>`.
    Float,
    /// `<i32>` integers.
    I32,
    /// `<u32>` integers.
    U32,
    /// IEEE 754 binary32 floats, source `<single-float>`.
    SingleFloat,
}

impl NumericKind {
    /// Returns the semantic value category of this numeric kind.
    #[must_use]
    pub const fn value_kind(self) -> ValueKind {
        match self {
            Self::Integer => ValueKind::I64,
            Self::Float => ValueKind::F64,
            Self::I32 => ValueKind::I32,
            Self::U32 => ValueKind::U32,
            Self::SingleFloat => ValueKind::F32,
        }
    }

    /// Returns the numeric kind of `kind`, when it is numeric.
    #[must_use]
    pub const fn of(kind: ValueKind) -> Option<Self> {
        match kind {
            ValueKind::I64 => Some(Self::Integer),
            ValueKind::F64 => Some(Self::Float),
            ValueKind::I32 => Some(Self::I32),
            ValueKind::U32 => Some(Self::U32),
            ValueKind::F32 => Some(Self::SingleFloat),
            _ => None,
        }
    }

    /// Returns whether this kind holds integers.
    #[must_use]
    pub const fn is_integer(self) -> bool {
        matches!(self, Self::Integer | Self::I32 | Self::U32)
    }

    /// Returns whether this kind holds IEEE 754 floats.
    #[must_use]
    pub const fn is_float(self) -> bool {
        matches!(self, Self::Float | Self::SingleFloat)
    }

    /// Returns the source name of this kind's type.
    #[must_use]
    pub const fn type_name(self) -> &'static str {
        match self {
            Self::Integer => "<integer>",
            Self::Float => "<double-float>",
            Self::I32 => "<i32>",
            Self::U32 => "<u32>",
            Self::SingleFloat => "<single-float>",
        }
    }
}

/// Semantic comparison operator.
///
/// On floats every operator follows IEEE 754: comparisons involving NaN are
/// false and `0.0 = -0.0` is true.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum CompareOp {
    /// Equality.
    Eq,
    /// Strictly less than.
    Lt,
    /// Less than or equal.
    Le,
    /// Strictly greater than.
    Gt,
    /// Greater than or equal.
    Ge,
}

impl CompareOp {
    /// Returns the operator that gives the same answer with the operands
    /// swapped: `a < b` is `b > a`.
    #[must_use]
    pub const fn reversed(self) -> Self {
        match self {
            Self::Eq => Self::Eq,
            Self::Lt => Self::Gt,
            Self::Le => Self::Ge,
            Self::Gt => Self::Lt,
            Self::Ge => Self::Le,
        }
    }
}

impl From<ast::CompareOp> for CompareOp {
    fn from(value: ast::CompareOp) -> Self {
        match value {
            ast::CompareOp::Eq => Self::Eq,
            ast::CompareOp::Lt => Self::Lt,
            ast::CompareOp::Le => Self::Le,
            ast::CompareOp::Gt => Self::Gt,
            ast::CompareOp::Ge => Self::Ge,
        }
    }
}

/// Built-in function on `<float>` values.
///
/// Builtins resolve by name only after user functions, generics, host
/// functions, and accessors, so a program may define its own `abs` or `max`
/// without conflict. Every argument must be a `<float>`; integers are not
/// converted implicitly. Arguments of one format compute in it; mixed
/// formats widen to `<double-float>`, like arithmetic. Operations with a
/// tape instruction lower inline, in either format; [`FloatBuiltin::Library`]
/// functions call the runtime host in binary64, so a `<single-float>`
/// argument widens exactly and the result rounds once back to binary32.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum FloatBuiltin {
    /// `abs(x)`: magnitude, clearing the sign bit.
    Abs,
    /// `min(x, y)`: IEEE 754-2019 `minimum`; NaN-propagating, `-0.0 < 0.0`.
    Min,
    /// `max(x, y)`: IEEE 754-2019 `maximum`; NaN-propagating, `-0.0 < 0.0`.
    Max,
    /// `remainder(x, y)`: `x - y * truncate(x / y)`, with the sign of `x`
    /// (Dylan `remainder`, C `fmod`).
    Remainder,
    /// `nan?(x)`: whether `x` is a NaN.
    IsNan,
    /// `finite?(x)`: whether `x` is neither infinite nor NaN.
    IsFinite,
    /// `floor(x)`: largest integral float not greater than `x`.
    Floor,
    /// `ceiling(x)`: smallest integral float not less than `x`.
    Ceiling,
    /// `round(x)`: nearest integral float, ties to even (Dylan `round`).
    Round,
    /// `truncate(x)`: integral part, rounding toward zero.
    Truncate,
    /// `sqrt(x)`: correctly rounded square root; NaN for negative `x`.
    Sqrt,
    /// A runtime library function such as `exp` or `sin`.
    Library(FloatFunction),
}

impl FloatBuiltin {
    /// Every float builtin, inline operations first.
    pub const ALL: &'static [Self] = &[
        Self::Abs,
        Self::Min,
        Self::Max,
        Self::Remainder,
        Self::IsNan,
        Self::IsFinite,
        Self::Floor,
        Self::Ceiling,
        Self::Round,
        Self::Truncate,
        Self::Sqrt,
        Self::Library(FloatFunction::Cbrt),
        Self::Library(FloatFunction::Exp),
        Self::Library(FloatFunction::Log),
        Self::Library(FloatFunction::Log2),
        Self::Library(FloatFunction::Log10),
        Self::Library(FloatFunction::Sin),
        Self::Library(FloatFunction::Cos),
        Self::Library(FloatFunction::Tan),
        Self::Library(FloatFunction::Asin),
        Self::Library(FloatFunction::Acos),
        Self::Library(FloatFunction::Atan),
        Self::Library(FloatFunction::Atan2),
        Self::Library(FloatFunction::Sinh),
        Self::Library(FloatFunction::Cosh),
        Self::Library(FloatFunction::Tanh),
        Self::Library(FloatFunction::Pow),
        Self::Library(FloatFunction::Hypot),
    ];

    /// Returns the Loko name that calls this builtin.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Abs => "abs",
            Self::Min => "min",
            Self::Max => "max",
            Self::Remainder => "remainder",
            Self::IsNan => "nan?",
            Self::IsFinite => "finite?",
            Self::Floor => "floor",
            Self::Ceiling => "ceiling",
            Self::Round => "round",
            Self::Truncate => "truncate",
            Self::Sqrt => "sqrt",
            Self::Library(function) => match function {
                FloatFunction::Cbrt => "cbrt",
                FloatFunction::Exp => "exp",
                FloatFunction::Log => "log",
                FloatFunction::Log2 => "log2",
                FloatFunction::Log10 => "log10",
                FloatFunction::Sin => "sin",
                FloatFunction::Cos => "cos",
                FloatFunction::Tan => "tan",
                FloatFunction::Asin => "asin",
                FloatFunction::Acos => "acos",
                FloatFunction::Atan => "atan",
                FloatFunction::Atan2 => "atan2",
                FloatFunction::Sinh => "sinh",
                FloatFunction::Cosh => "cosh",
                FloatFunction::Tanh => "tanh",
                FloatFunction::Pow => "pow",
                FloatFunction::Hypot => "hypot",
            },
        }
    }

    /// Returns the builtin called `name`, if any.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|builtin| builtin.name() == name)
    }

    /// Returns the number of `<float>` arguments.
    #[must_use]
    pub const fn arity(self) -> usize {
        match self {
            Self::Min | Self::Max | Self::Remainder => 2,
            Self::Abs
            | Self::IsNan
            | Self::IsFinite
            | Self::Floor
            | Self::Ceiling
            | Self::Round
            | Self::Truncate
            | Self::Sqrt => 1,
            Self::Library(function) => function.arity(),
        }
    }

    /// Returns the result category for binary64 arguments: `<boolean>` for
    /// predicates, otherwise `<double-float>`. Single-float arguments give a
    /// single-float result.
    #[must_use]
    pub const fn result_kind(self) -> ValueKind {
        match self {
            Self::IsNan | Self::IsFinite => ValueKind::Bool,
            _ => ValueKind::F64,
        }
    }
}

/// Built-in read-only runtime operation exposed by the Interloko kernel.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Intrinsic {
    /// Returns a value's runtime class metaobject as `<object>`.
    ObjectClass,
    /// Returns the name of a class metaobject.
    ClassName,
    /// Returns the direct superclass metaobject for a class, or `#f`.
    ClassDirectSuperclass,
    /// Returns direct slot-descriptor metaobjects for a class.
    ClassDirectSlots,
    /// Returns finalized effective slot-descriptor metaobjects for a class.
    ClassEffectiveSlots,
    /// Returns a slot descriptor's source name.
    SlotName,
    /// Returns a slot descriptor's declared type text.
    SlotType,
    /// Returns a slot descriptor's construction init keyword text.
    SlotInitKeyword,
    /// Returns whether a slot descriptor names a writable slot.
    SlotMutable,
    /// Returns a slot descriptor's getter accessor name.
    SlotGetter,
    /// Returns a slot descriptor's setter generic metaobject, or `#f`.
    SlotSetter,
    /// Returns the name of a generic-function metaobject.
    GenericFunctionName,
    /// Returns method metaobjects attached to a generic function.
    GenericFunctionMethods,
    /// Returns the generic-function metaobject implemented by a method.
    MethodGenericFunction,
    /// Returns class metaobjects for a method's specializers.
    MethodSpecializers,
    /// `size(c)` of a `<vector>` (a `<stretchy-vector>` too) or a
    /// `<table>`: its number of elements or entries.
    CollectionSize,
    /// `element(v, i)` of a vector: its element at `i` as `<object>`. An
    /// index outside the vector signals a `type-error.range` whose expected
    /// type is the vector's indices, and whose `use-value` replacement is
    /// an index, checked again.
    VectorElement,
    /// `element(v, i, default: d)` of a vector: its element at `i`, or `d`
    /// when `i` is outside it.
    VectorElementOr,
    /// `element-setter(x, v, i)`, which `v[i] := x` writes: stores `x` at
    /// `i` and returns it. An index outside the vector signals as
    /// [`Self::VectorElement`] does, and a store into a literal vector,
    /// which is constant, signals an `<immutable-collection-error>`.
    VectorElementSetter,
    /// `add!(v, x)`: adds `x` at the end of a `<stretchy-vector>` and
    /// returns the vector.
    StretchyAdd,
    /// `element(t, k)` of a `<table>`: the value stored under `k`. A key the
    /// table lacks signals a `<not-found-error>`, whose `use-value`
    /// replacement is the value.
    TableElement,
    /// `element(t, k, default: d)` of a `<table>`: the value stored under
    /// `k`, or `d`.
    TableElementOr,
    /// `element-setter(x, t, k)`, which `t[k] := x` writes: stores `x` under
    /// `k` and returns it.
    TableElementSetter,
    /// `key-exists?(t, k)`: whether a `<table>` has the key `k`.
    TableKeyExists,
    /// `remove-key!(t, k)`: removes `k`'s entry from a `<table>`, returning
    /// whether it had one.
    TableRemoveKey,
    /// `make(<vector>, size: n, fill: x)`: a new `<vector>` of `n`
    /// elements, each `x`. It has no name of its own.
    MakeVector,
    /// `make(<stretchy-vector>, size: n, fill: x)`: a new
    /// `<stretchy-vector>` of `n` elements, each `x`. It has no name of its
    /// own.
    MakeStretchyVector,
    /// `make(<table>)`: a new empty `<table>`. It has no name of its own.
    MakeTable,
    /// A `<table>`'s iteration version, which changes whenever its keys do.
    /// It has no name of its own: `for` reads it.
    TableVersion,
    /// A `<table>`'s number of entry positions, the limit of a `for` over
    /// it. It has no name of its own.
    TablePositions,
    /// `(table, from, version)`: the table's first entry position at or
    /// after `from`, or its number of positions. A table whose version is
    /// no longer `version` signals a `<collection-modified-error>`. It has
    /// no name of its own.
    TableNextPosition,
    /// `(table, position, version)`: the value of a `<table>`'s entry at a
    /// position. A table whose version is no longer `version`, or a
    /// position holding no entry, signals a `<collection-modified-error>`.
    /// It has no name of its own.
    TablePositionValue,
    /// The key of a `<table>`'s entry at a position, as
    /// [`Self::TablePositionValue`] reads its value.
    TablePositionKey,
    /// Whether a vector is constant, as a literal is. It has no name of
    /// its own.
    VectorConstant,
    /// Renders a float as its shortest round-trip literal text, such as
    /// `1.0`, `2.5e-7`, `inf`, or `nan`; a `<single-float>` carries its
    /// `f32` suffix, as in `0.1f32`.
    FloatToString,
    /// Renders an integer in decimal.
    IntegerToString,
    /// `$unsupplied`, the value of a keyword argument a call does not pass
    /// when the keyword has no default: one object, which nothing else is
    /// `==`. It has no name of its own.
    Unsupplied,
    /// The marker a call through a callable value passes for a keyword it
    /// does not pass, distinct from `$unsupplied`: only the value's entry
    /// sees it, and replaces it with the keyword's default. It has no name.
    KeywordAbsent,
    /// Returns a new string holding two strings joined in order.
    Concatenate,
    /// `instance?(value, type)` with a type object computed at run time,
    /// such as a `<type-error>`'s expected type: whether the value is an
    /// instance of it. A type the program writes, such as `<circle>`, is
    /// tested by [`Expr::InstanceOf`] or [`Expr::InstanceOfLimited`].
    InstanceOfType,
    /// Returns a `<limited-integer>`'s base class, `<integer>`.
    LimitedIntegerBase,
    /// Returns a `<limited-integer>`'s lower bound, or `#f` when it has
    /// none.
    LimitedIntegerMin,
    /// Returns a `<limited-integer>`'s upper bound, or `#f` when it has
    /// none.
    LimitedIntegerMax,
    /// Returns the class a `<subclass-type>` bounds.
    SubclassTypeClass,
    /// Returns a type object's name as Loko writes the type: `<circle>`,
    /// `<i32>`, `limited(<integer>, min: 0, max: 255)` or
    /// `subclass(<shape>)`.
    TypeName,
    /// A text operation the runtime host serves, such as `digit?` or
    /// `as(<character>, i)`.
    Text(TextFunction),
    /// One step of a `for` over a `<string>`: the character at the
    /// position in its second argument, a hidden local of the loop, which it
    /// advances past that character. Only the plan of a `for` over a known
    /// `<string>` makes it, with positions it made itself
    /// from the start of the string to its end, so the position always
    /// starts a character; the step reads and advances it with one decode.
    StringStep,
    /// Compares two `<character>`s by scalar value, inline.
    CharCompare(CompareOp),
    /// `as(<integer>, c)`: a `<character>`'s scalar value, inline.
    CharToInteger,
    /// Compares two `<string-position>`s by byte offset, inline.
    PositionCompare(CompareOp),
    /// `byte-offset(p)`: a `<string-position>`'s byte offset, inline.
    PositionToInteger,
    /// `pair(head, tail)`: a new `<pair>` of two objects.
    ListPair,
    /// `head(list)`: a pair's head, or `#()` for the empty list.
    ListHead,
    /// `tail(list)`: a pair's tail, or `#()` for the empty list.
    ListTail,
    /// `head-setter(value, pair)`: stores a pair's head and returns it.
    ListHeadSetter,
    /// `tail-setter(value, pair)`: stores a pair's tail and returns it.
    ListTailSetter,
    /// `#()`, the empty list. It has no name of its own: the literal
    /// writes it.
    EmptyList,
    /// One result of an integer division, which the runtime host computes.
    /// Only the division builtins (`floor/` and the others) call it, with a
    /// divisor that is neither zero nor `-1`.
    IntegerDivision(IntegerDivision),
}

/// Semantic expression.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Expr {
    /// Integer constant.
    ConstI64 {
        /// Constant value.
        value: i64,
        /// Source span.
        span: Span,
    },
    /// Float constant.
    ConstF64 {
        /// Constant value, compared by bit pattern.
        value: FloatBits,
        /// Source span.
        span: Span,
    },
    /// `<i32>`, `<u32>` or `<single-float>` constant.
    Const32 {
        /// Constant value; floats compare by bit pattern.
        value: Number32,
        /// Source span.
        span: Span,
    },
    /// Boolean constant.
    ConstBool {
        /// Constant value.
        value: bool,
        /// Source span.
        span: Span,
    },
    /// `<character>` constant.
    ConstChar {
        /// Constant Unicode scalar value.
        value: char,
        /// Source span.
        span: Span,
    },
    /// String literal value.
    StringLiteral {
        /// Decoded literal value.
        value: String,
        /// Built-in string class.
        class: ClassId,
        /// Source span.
        span: Span,
    },
    /// Symbol literal value.
    SymbolLiteral {
        /// Interned symbol name.
        name: String,
        /// Built-in symbol class.
        class: ClassId,
        /// Source span.
        span: Span,
    },
    /// Immutable vector literal.
    VectorLiteral {
        /// Ordered element expressions.
        elements: Vec<Expr>,
        /// Built-in vector class.
        class: ClassId,
        /// Source span.
        span: Span,
    },
    /// Multiple values produced for return or destructuring contexts.
    Values {
        /// Ordered value expressions.
        values: Vec<Expr>,
        /// Result value categories in order.
        result_kinds: Vec<ValueKind>,
        /// Source span.
        span: Span,
    },
    /// Resolved local reference.
    Local {
        /// Local identifier.
        local: LocalId,
        /// Value category at this use site, including local refinements.
        result_kind: ValueKind,
        /// Typed callable signature at this use site, when known.
        callable_signature: Option<CallableSignature>,
        /// Source span.
        span: Span,
    },
    /// Resolved closure capture reference.
    Capture {
        /// Capture identifier.
        capture: CaptureId,
        /// Value category at this use site.
        result_kind: ValueKind,
        /// Typed callable signature at this use site, when known.
        callable_signature: Option<CallableSignature>,
        /// Source span.
        span: Span,
    },
    /// Immutable top-level constant reference.
    ConstantRef {
        /// Referenced constant.
        constant: ConstantId,
        /// Constant value category.
        result_kind: ValueKind,
        /// Typed callable signature when the constant is a typed callable value.
        callable_signature: Option<CallableSignature>,
        /// Source span.
        span: Span,
    },
    /// A slot's default, evaluated by running its
    /// [`SlotInitializer`] in a frame of its own.
    SlotDefault {
        /// Class that declares the slot.
        class: ClassId,
        /// The slot's id among that class's direct slots.
        slot: SlotId,
        /// Slot value category.
        result_kind: ValueKind,
        /// Typed callable signature when the slot holds a typed callable.
        callable_signature: Option<CallableSignature>,
        /// Source span of the default.
        span: Span,
    },
    /// Resolved class object value.
    ClassObject {
        /// Nominal class represented by this value.
        class: ClassId,
        /// Source span.
        span: Span,
    },
    /// A type object the program writes that is not a class:
    /// `limited(<integer>, min: 0, max: 255)`, `<i32>` or `<u32>`.
    TypeObject {
        /// The type.
        object: TypeObject,
        /// The built-in class of the type object, `<limited-integer>`.
        class: ClassId,
        /// Source span.
        span: Span,
    },
    /// Compile-time-known callable value.
    KnownCallable {
        /// Known callable identity.
        callable: KnownCallable,
        /// Source span.
        span: Span,
    },
    /// Anonymous function value with an explicit capture vector.
    Closure {
        /// Closure body.
        closure: ClosureId,
        /// Captures read from the enclosing context in environment order.
        captures: Vec<Capture>,
        /// Result value category.
        result_kind: ValueKind,
        /// Typed callable signature for this closure value.
        callable_signature: CallableSignature,
        /// Source span.
        span: Span,
    },
    /// Resolved generic-function metaobject value.
    GenericFunctionObject {
        /// Generic function represented by this value.
        generic: GenericFunctionId,
        /// Source span.
        span: Span,
    },
    /// Built-in runtime intrinsic call.
    IntrinsicCall {
        /// Intrinsic operation.
        intrinsic: Intrinsic,
        /// Argument expressions.
        args: Vec<Expr>,
        /// Result value category.
        result_kind: ValueKind,
        /// Source span.
        span: Span,
    },
    /// Call through a function declared by the embedding host.
    HostCall {
        /// Registry-local host function.
        function: HostFunctionId,
        /// Argument expressions.
        args: Vec<Expr>,
        /// Resolved result category.
        result_kind: ValueKind,
        /// Source span.
        span: Span,
    },
    /// Resolved direct function call.
    DirectCall {
        /// Callee function.
        function: FunctionId,
        /// Argument expressions.
        args: Vec<Expr>,
        /// Source span.
        span: Span,
    },
    /// Resolved generic call.
    GenericCall {
        /// Generic function.
        generic: GenericFunctionId,
        /// Argument expressions.
        args: Vec<Expr>,
        /// Dispatch check site.
        site: SiteId,
        /// Source span.
        span: Span,
    },
    /// Call through a first-class callable value.
    CallableCall {
        /// Callable expression.
        callable: Box<Expr>,
        /// Argument expressions.
        args: Vec<Expr>,
        /// How `args` pass the value its arguments.
        arguments: CallArguments,
        /// Expected argument categories for this indirect call.
        arg_kinds: Vec<ValueKind>,
        /// The keywords the last `keywords.len()` arguments pass, each a
        /// boxed `<object>`: for a typed callable, every keyword of its
        /// signature in declaration order, the keyword-absent marker
        /// ([`Intrinsic::KeywordAbsent`]) for one the call does not pass;
        /// for an untyped one, those the call passes, in source order.
        keywords: Vec<String>,
        /// Result value categories in return order.
        result_kinds: Vec<ValueKind>,
        /// Typed callable signatures for callable results, when known.
        result_callable_sigs: Vec<Option<CallableSignature>>,
        /// Source span.
        span: Span,
    },
    /// Recoverable condition signal.
    Signal {
        /// Condition object expression.
        condition: Box<Expr>,
        /// Statically known condition class.
        condition_class: ClassId,
        /// Result categories supplied by the active restart.
        result_kinds: Vec<ValueKind>,
        /// Typed callable signatures for signal results, when known.
        result_callable_sigs: Vec<Option<CallableSignature>>,
        /// Source span.
        span: Span,
    },
    /// Reads the class object for a known runtime object.
    ClassOf {
        /// Runtime object expression.
        object: Box<Expr>,
        /// Statically known object class.
        class: ClassId,
        /// Source span.
        span: Span,
    },
    /// Runtime class membership test.
    InstanceOf {
        /// Tested value.
        value: Box<Expr>,
        /// Target class.
        class: ClassId,
        /// Instance test site.
        site: SiteId,
        /// Whether an `as` makes the test, to pick the conversion a boxed
        /// number takes by its class, rather than source asking with
        /// `instance?`. Typing reports it as part of the `as`.
        conversion: bool,
        /// Source span.
        span: Span,
    },
    /// Runtime membership test for a limited integer type, such as `<u32>`
    /// or `limited(<integer>, min: 0)`: whether the value is an `<integer>`
    /// in the type's range.
    InstanceOfLimited {
        /// Tested value.
        value: Box<Expr>,
        /// The type's range.
        range: IntRange,
        /// Instance test site.
        site: SiteId,
        /// Source span.
        span: Span,
    },
    /// Runtime checked object cast.
    Cast {
        /// Cast value.
        value: Box<Expr>,
        /// Target class.
        class: ClassId,
        /// Cast check site.
        site: SiteId,
        /// Whether source asked for the check with `as(...)`, rather than
        /// the compiler inserting it where a value meets a declaration.
        /// Strict typing keeps an explicit check, which is how strict code
        /// checks deliberately, but must prove an inserted one.
        explicit: bool,
        /// Source span.
        span: Span,
    },
    /// Runtime check that a value meeting a declaration of a union type,
    /// such as `false-or(<node>)`, is one of its values: the union's
    /// counterpart of an inserted [`Self::Cast`]. A failure signals a
    /// `<type-error>` (`type-error.cast`) expecting the union, whose
    /// `use-value` replacement the check tests again. The value is a boxed
    /// `<object>`, and this is the only expression of kind
    /// [`ValueKind::Union`].
    CheckUnion {
        /// Checked value.
        value: Box<Expr>,
        /// The declaration's union.
        union: UnionId,
        /// Check site.
        site: SiteId,
        /// Source span.
        span: Span,
    },
    /// Runtime object construction of a class named by a class literal.
    MakeObject {
        /// Class object expression.
        class: Box<Expr>,
        /// Statically known nominal class to instantiate.
        class_id: ClassId,
        /// Explicit init arguments in source order.
        init_args: Vec<InitArg>,
        /// Planned field initializers in initialization-plan order.
        fields: Vec<FieldInit>,
        /// Source span.
        span: Span,
    },
    /// Runtime object construction of the class a class value names at run
    /// time, such as `make(class-of(x))`.
    ///
    /// The value may name `bound` or any subclass, so the object allocated is
    /// the value's own class, and the result is only known to be in `bound`'s
    /// cone. Init arguments are checked against `bound` statically; each
    /// candidate class completes them with its own defaults. A class value
    /// outside the candidates, or a candidate needing an init keyword the
    /// call does not pass, traps.
    MakeRuntimeClass {
        /// Class object expression.
        class: Box<Expr>,
        /// Static bound on the class the value names.
        bound: ClassId,
        /// Explicit init arguments in source order, evaluated once before the
        /// class is chosen.
        init_args: Vec<InitArg>,
        /// Classes the value may name, in class id order.
        candidates: Vec<MakeCandidate>,
        /// Source span.
        span: Span,
    },
    /// Getter accessor call.
    AccessorCall {
        /// Stable accessor identity.
        accessor: DefinitionId,
        /// Receiver expression.
        receiver: Box<Expr>,
        /// Receiver class.
        class: ClassId,
        /// Slot being read.
        slot: SlotId,
        /// Slot value category.
        result_kind: ValueKind,
        /// Source span.
        span: Span,
    },
    /// Native slot write performed by a synthesized setter method.
    SlotWrite {
        /// Stable setter method identity.
        setter: DefinitionId,
        /// Receiver expression.
        receiver: Box<Expr>,
        /// Assigned value expression.
        value: Box<Expr>,
        /// Receiver class.
        class: ClassId,
        /// Slot being written.
        slot: SlotId,
        /// Slot value category.
        result_kind: ValueKind,
        /// Source span.
        span: Span,
    },
    /// Binary arithmetic expression.
    Binary {
        /// Operator.
        op: BinaryOp,
        /// Numeric kind shared by both operands and the result.
        kind: NumericKind,
        /// Left operand.
        lhs: Box<Expr>,
        /// Right operand.
        rhs: Box<Expr>,
        /// Check site of integer arithmetic, which can overflow; `None` for
        /// float arithmetic, which cannot trap.
        site: Option<SiteId>,
        /// Source span.
        span: Span,
    },
    /// Numeric comparison.
    Compare {
        /// Operator.
        op: CompareOp,
        /// Numeric kind shared by both operands.
        kind: NumericKind,
        /// Left operand.
        lhs: Box<Expr>,
        /// Right operand.
        rhs: Box<Expr>,
        /// Source span.
        span: Span,
    },
    /// Exact comparison of one `<integer>` with one binary64 float, as
    /// mathematical values; see [`crate::promotion`].
    MixedCompare {
        /// Operator.
        op: CompareOp,
        /// Numeric kind of the left operand, [`NumericKind::Integer`] or
        /// [`NumericKind::Float`]; the right operand has the other kind.
        lhs_kind: NumericKind,
        /// Left operand.
        lhs: Box<Expr>,
        /// Right operand.
        rhs: Box<Expr>,
        /// Source span.
        span: Span,
    },
    /// Conversion between numeric kinds, from source such as
    /// `as(<double-float>, n)` or `as(<integer>, x)`, or inserted by the
    /// promotion rules.
    ///
    /// Widening is exact. Integer to float, and binary64 to binary32, round
    /// to nearest, ties to even. Narrowing an integer signals a
    /// `<type-error>` unless the value is in the target's range, and float
    /// to integer is exact: it signals one unless the operand is an
    /// integral value in range, so rounding is always an explicit
    /// `round`/`floor`/... choice.
    Convert {
        /// Numeric kind of the result; the operand has another kind.
        to: NumericKind,
        /// Converted operand.
        value: Box<Expr>,
        /// Conversion check site.
        site: SiteId,
        /// Whether source asked for the check with `as(...)`, rather than
        /// the compiler inserting it where a value meets a declaration.
        /// Strict typing keeps an explicit check, which is how strict code
        /// checks deliberately, but must prove an inserted one.
        explicit: bool,
        /// Source span.
        span: Span,
    },
    /// Check that an integer is in a limited type's range: from source
    /// `as(limited(<integer>, ...), n)`, or inserted where a value reaches a
    /// declaration of a limited type (an argument for a limited parameter, a
    /// `let` binding, a slot write, a constant, or a definition's result).
    ///
    /// The operand is an `<integer>`, `<i32>` or `<u32>`, and the result is
    /// the `<integer>` it is. A value outside the range signals a
    /// `<type-error>` whose `use-value` replacement is checked again, so the
    /// result is always in range.
    CheckRange {
        /// Checked operand.
        value: Box<Expr>,
        /// Range the result is in.
        range: IntRange,
        /// Range check site.
        site: SiteId,
        /// Whether source asked for the check with `as(...)`, rather than
        /// the compiler inserting it where a value meets a declaration.
        /// Strict typing keeps an explicit check, which is how strict code
        /// checks deliberately, but must prove an inserted one.
        explicit: bool,
        /// Source span.
        span: Span,
    },
    /// Call of a built-in float function.
    FloatCall {
        /// Called builtin.
        builtin: FloatBuiltin,
        /// `<float>` argument expressions.
        args: Vec<Expr>,
        /// Source span.
        span: Span,
    },
    /// Arithmetic negation, from source unary `-`.
    ///
    /// Float negation flips the sign bit, so `-0.0` and `-(0.0)` are both
    /// negative zero; it is not `0.0 - x`.
    Negate {
        /// Numeric kind of the operand and result.
        kind: NumericKind,
        /// Negated operand.
        value: Box<Expr>,
        /// Check site of integer negation, which can overflow; `None` for
        /// float negation.
        site: Option<SiteId>,
        /// Source span.
        span: Span,
    },
    /// Equality for runtime value objects where identity/content equality is defined.
    ValueEqual {
        /// Left operand.
        lhs: Box<Expr>,
        /// Right operand.
        rhs: Box<Expr>,
        /// Operand value category.
        kind: ValueKind,
        /// Source span.
        span: Span,
    },
    /// Identity, `==`: whether two values are the same object. Both operands
    /// are boxed values; integer operands lower to an integer compare instead.
    Identical {
        /// Left operand.
        lhs: Box<Expr>,
        /// Right operand.
        rhs: Box<Expr>,
        /// Source span.
        span: Span,
    },
    /// Assignment of a `let` local, `name := value`, whose value is the
    /// local's new value.
    ///
    /// The value already has the local's category and, for a limited
    /// local, passed its range check.
    AssignLocal {
        /// Assigned local.
        local: LocalId,
        /// The local's declared category, which is the result's.
        result_kind: ValueKind,
        /// The local's typed callable signature, when it has one.
        callable_signature: Option<CallableSignature>,
        /// Assigned value.
        value: Box<Expr>,
        /// Source span.
        span: Span,
    },
    /// Assignment of a shared enclosing local through a closure's capture,
    /// `name := value`, whose value is the local's new value.
    ///
    /// The capture holds the local's cell; see [`Local::shared`]. The value
    /// is already checked as for [`Self::AssignLocal`].
    AssignCapture {
        /// Assigned capture, which is [shared](Capture::shared).
        capture: CaptureId,
        /// The local's declared category, which is the result's.
        result_kind: ValueKind,
        /// The local's typed callable signature, when it has one.
        callable_signature: Option<CallableSignature>,
        /// Assigned value.
        value: Box<Expr>,
        /// Source span.
        span: Span,
    },
    /// Conditional loop: evaluates `test` and, while it asks for another
    /// iteration, the body. Produces no values.
    Loop {
        /// Whether the body runs while or until the test is `#t`.
        kind: LoopKind,
        /// `<boolean>` test, evaluated before each iteration.
        test: Box<Expr>,
        /// Body evaluated for effect; its locals are scoped to one
        /// iteration.
        body: Box<Block>,
        /// Source span.
        span: Span,
    },
    /// Conditional expression.
    If {
        /// Boolean condition.
        condition: Box<Expr>,
        /// Optional local refinement applied to the true branch.
        refinement: Option<Refinement>,
        /// Expression evaluated when the condition is true.
        then_branch: Box<Expr>,
        /// Expression evaluated when the condition is false.
        else_branch: Box<Expr>,
        /// Source span.
        span: Span,
    },
    /// Evaluates `value` for its effects and produces no values.
    ///
    /// An arm of a conditional without a default body, such as `if (c) f()
    /// end`, is discarded this way: the conditional produces no values.
    Discard {
        /// Expression whose values are dropped.
        value: Box<Expr>,
        /// Source span.
        span: Span,
    },
    /// Recoverable condition handler expression.
    Handle {
        /// Handled body expression.
        body: Box<Expr>,
        /// Restart clause for the handled body.
        restart: Restart,
        /// Source span.
        span: Span,
    },
    /// Dylan-style `block` expression whose value is its body's.
    ///
    /// The cleanup body runs on every exit from the body, normal or not.
    Block {
        /// Exit procedure bound for the body, when present.
        exit: Option<BlockExit>,
        /// Protected body; its locals are scoped to the block.
        body: Box<Block>,
        /// Cleanup body, evaluated for effect.
        cleanup: Option<Box<Block>>,
        /// Source span.
        span: Span,
    },
    /// Placeholder for semantically invalid code.
    Error {
        /// Source span.
        span: Span,
    },
}

impl Expr {
    /// Whether this is `$unsupplied`, which a call passes for a keyword
    /// argument it does not pass and that has no default.
    #[must_use]
    pub fn is_unsupplied(&self) -> bool {
        matches!(
            self,
            Self::IntrinsicCall {
                intrinsic: Intrinsic::Unsupplied,
                ..
            }
        )
    }

    /// Visits this expression's direct subexpressions in evaluation order,
    /// including those of the bodies it contains. A closure's body is code
    /// of its own and is not visited.
    pub fn for_each_child<'e>(&'e self, mut visit: impl FnMut(&'e Self)) {
        match self {
            Self::VectorLiteral {
                elements: items, ..
            }
            | Self::Values { values: items, .. }
            | Self::IntrinsicCall { args: items, .. }
            | Self::HostCall { args: items, .. }
            | Self::DirectCall { args: items, .. }
            | Self::GenericCall { args: items, .. }
            | Self::FloatCall { args: items, .. } => items.iter().for_each(visit),
            Self::CallableCall { callable, args, .. } => {
                visit(callable);
                args.iter().for_each(visit);
            }
            Self::Convert { value: inner, .. }
            | Self::CheckRange { value: inner, .. }
            | Self::Negate { value: inner, .. }
            | Self::Signal {
                condition: inner, ..
            }
            | Self::ClassOf { object: inner, .. }
            | Self::InstanceOf { value: inner, .. }
            | Self::InstanceOfLimited { value: inner, .. }
            | Self::Cast { value: inner, .. }
            | Self::CheckUnion { value: inner, .. }
            | Self::AccessorCall {
                receiver: inner, ..
            }
            | Self::AssignLocal { value: inner, .. }
            | Self::AssignCapture { value: inner, .. }
            | Self::Discard { value: inner, .. } => visit(inner),
            Self::MakeObject { class, fields, .. } => {
                visit(class);
                fields.iter().for_each(|field| visit(&field.value));
            }
            Self::MakeRuntimeClass {
                class,
                init_args,
                candidates,
                ..
            } => {
                visit(class);
                init_args.iter().for_each(|arg| visit(&arg.value));
                candidates
                    .iter()
                    .flat_map(|candidate| &candidate.defaults)
                    .for_each(|field| visit(&field.value));
            }
            Self::SlotWrite {
                receiver: lhs,
                value: rhs,
                ..
            }
            | Self::Binary { lhs, rhs, .. }
            | Self::Compare { lhs, rhs, .. }
            | Self::MixedCompare { lhs, rhs, .. }
            | Self::ValueEqual { lhs, rhs, .. }
            | Self::Identical { lhs, rhs, .. } => {
                visit(lhs);
                visit(rhs);
            }
            Self::Loop { test, body, .. } => {
                visit(test);
                body.for_each_expr(visit);
            }
            Self::If {
                condition,
                then_branch,
                else_branch,
                ..
            } => {
                visit(condition);
                visit(then_branch);
                visit(else_branch);
            }
            Self::Handle { body, restart, .. } => {
                visit(body);
                if let Some(guard) = &restart.guard {
                    visit(guard);
                }
                visit(&restart.body);
            }
            Self::Block { body, cleanup, .. } => {
                body.for_each_expr(&mut visit);
                if let Some(cleanup) = cleanup {
                    cleanup.for_each_expr(&mut visit);
                }
            }
            Self::Closure { .. }
            | Self::ConstI64 { .. }
            | Self::ConstF64 { .. }
            | Self::Const32 { .. }
            | Self::ConstBool { .. }
            | Self::ConstChar { .. }
            | Self::StringLiteral { .. }
            | Self::SymbolLiteral { .. }
            | Self::Local { .. }
            | Self::Capture { .. }
            | Self::ConstantRef { .. }
            | Self::SlotDefault { .. }
            | Self::ClassObject { .. }
            | Self::TypeObject { .. }
            | Self::KnownCallable { .. }
            | Self::GenericFunctionObject { .. }
            | Self::Error { .. } => {}
        }
    }

    /// The locals an assignment in this expression assigns, outside any
    /// closure in it (a closure cannot assign what it captures), each once.
    #[must_use]
    pub fn assigned_locals(&self) -> Vec<LocalId> {
        let mut out = Vec::new();
        self.collect_assigned(&mut out);
        out
    }

    fn collect_assigned(&self, out: &mut Vec<LocalId>) {
        let assigned = match self {
            Self::AssignLocal { local, .. } => Some(local),
            // A string loop's step advances its position local in place.
            Self::IntrinsicCall {
                intrinsic: Intrinsic::StringStep,
                args,
                ..
            } => match args.as_slice() {
                [_, Self::Local { local, .. }] => Some(local),
                _ => None,
            },
            _ => None,
        };
        if let Some(local) = assigned
            && !out.contains(local)
        {
            out.push(*local);
        }
        self.for_each_child(|child| child.collect_assigned(out));
    }

    /// Returns this expression's source span.
    #[must_use]
    pub const fn span(&self) -> Span {
        match self {
            Self::ConstI64 { span, .. }
            | Self::ConstF64 { span, .. }
            | Self::Const32 { span, .. }
            | Self::CheckRange { span, .. }
            | Self::ConstBool { span, .. }
            | Self::ConstChar { span, .. }
            | Self::StringLiteral { span, .. }
            | Self::SymbolLiteral { span, .. }
            | Self::VectorLiteral { span, .. }
            | Self::Values { span, .. }
            | Self::Local { span, .. }
            | Self::Capture { span, .. }
            | Self::ConstantRef { span, .. }
            | Self::SlotDefault { span, .. }
            | Self::ClassObject { span, .. }
            | Self::TypeObject { span, .. }
            | Self::KnownCallable { span, .. }
            | Self::Closure { span, .. }
            | Self::GenericFunctionObject { span, .. }
            | Self::IntrinsicCall { span, .. }
            | Self::HostCall { span, .. }
            | Self::DirectCall { span, .. }
            | Self::GenericCall { span, .. }
            | Self::CallableCall { span, .. }
            | Self::Signal { span, .. }
            | Self::ClassOf { span, .. }
            | Self::InstanceOf { span, .. }
            | Self::InstanceOfLimited { span, .. }
            | Self::Cast { span, .. }
            | Self::CheckUnion { span, .. }
            | Self::MakeObject { span, .. }
            | Self::MakeRuntimeClass { span, .. }
            | Self::AccessorCall { span, .. }
            | Self::SlotWrite { span, .. }
            | Self::Binary { span, .. }
            | Self::Negate { span, .. }
            | Self::Convert { span, .. }
            | Self::FloatCall { span, .. }
            | Self::Compare { span, .. }
            | Self::MixedCompare { span, .. }
            | Self::ValueEqual { span, .. }
            | Self::Identical { span, .. }
            | Self::AssignLocal { span, .. }
            | Self::AssignCapture { span, .. }
            | Self::Loop { span, .. }
            | Self::If { span, .. }
            | Self::Discard { span, .. }
            | Self::Handle { span, .. }
            | Self::Block { span, .. }
            | Self::Error { span } => *span,
        }
    }
}

/// Exit procedure bound by a `block` expression.
///
/// The local holds a first-class `<callable>` taking the block's result
/// values. Calling it transfers them to the block, running crossed cleanups;
/// calling it after the block's extent has ended is a runtime error.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BlockExit {
    /// Local bound to the exit procedure.
    pub local: LocalId,
    /// Block result categories, which are also the exit's parameters.
    pub result_kinds: Vec<ValueKind>,
}

/// Semantic restart clause for a lexical handler.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Restart {
    /// Nominal condition class handled by this restart.
    pub specializer: ClassId,
    /// Optional handler-local bound to the signaled condition object.
    pub condition_local: Option<LocalId>,
    /// Guard closure taking the condition and returning `<boolean>`. It runs
    /// on the signalling stack during handler search; `#f` declines.
    pub guard: Option<Box<Expr>>,
    /// Handler body evaluated when a matching condition is signaled.
    pub body: Box<Expr>,
    /// Result categories of the whole `handle`: the join of the protected
    /// body's results and the handler body's results.
    pub result_kinds: Vec<ValueKind>,
    /// Typed callable signatures for those results, when known.
    pub result_callable_sigs: Vec<Option<CallableSignature>>,
    /// Source span.
    pub span: Span,
}

/// Lowers an AST module to semantic IR.
#[must_use]
pub fn lower(module: &ast::Module) -> Module {
    lower_with_host_registry(module, &HostMetaRegistry::new())
}

/// Lowers an AST module with host-backed metaobject declarations.
#[must_use]
pub fn lower_with_host_registry(module: &ast::Module, registry: &HostMetaRegistry) -> Module {
    let host_functions = registry
        .functions
        .iter()
        .map(|function| function.name.as_str())
        .collect::<Vec<_>>();
    let module = slot_init::desugar(module);
    let keywords::Desugared {
        module,
        functions,
        generics,
    } = keywords::desugar(&module, &host_functions);
    let mut lowering = Lowering::new(&module, registry, functions, generics);
    lowering.lower_module(&module)
}

#[derive(Clone, Debug)]
struct FunctionSymbol {
    name: String,
    id: FunctionId,
    /// The parameters' kinds, a `#rest` parameter's last.
    param_kinds: Vec<ValueKind>,
    /// Whether the last parameter is a `#rest` parameter.
    rest: bool,
    param_callable_sigs: Vec<Option<CallableSignature>>,
    param_ranges: Vec<Option<IntRange>>,
    return_kinds: Vec<ValueKind>,
    return_callable_sigs: Vec<Option<CallableSignature>>,
    return_ranges: Vec<Option<IntRange>>,
    return_annotation: Option<Vec<ValueKind>>,
    span: Span,
}

impl FunctionSymbol {
    fn arity(&self) -> usize {
        self.param_kinds.len()
    }

    /// The number of arguments a call passes at least: every parameter's,
    /// or every one before the `#rest` parameter.
    fn required(&self) -> usize {
        self.arity() - usize::from(self.rest)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ResolvedType {
    kind: ValueKind,
    callable_signature: Option<CallableSignature>,
    /// The range a `limited(<integer>, ...)` type declares; `None` for
    /// every other type, `<integer>` itself included.
    range: Option<IntRange>,
}

/// A definition's resolved result annotation; see
/// `Lowering::resolve_declared_results`.
struct DeclaredResults {
    /// The declared kinds, or `None` for an open result.
    kinds: Option<Vec<ValueKind>>,
    callable_sigs: Vec<Option<CallableSignature>>,
    ranges: Vec<Option<IntRange>>,
}

/// Resolved types of a list of values, such as a result annotation.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct ResolvedResults {
    kinds: Vec<ValueKind>,
    callable_sigs: Vec<Option<CallableSignature>>,
    ranges: Vec<Option<IntRange>>,
}

/// Visits `expr` and every expression its own code evaluates, in evaluation
/// order. Closure bodies are not visited; a constant's value is not either.
pub fn visit_evaluated(expr: &Expr, visit: &mut impl FnMut(&Expr)) {
    use Expr as E;
    match expr {
        E::VectorLiteral {
            elements: items, ..
        }
        | E::Values { values: items, .. }
        | E::IntrinsicCall { args: items, .. }
        | E::HostCall { args: items, .. }
        | E::DirectCall { args: items, .. }
        | E::GenericCall { args: items, .. }
        | E::FloatCall { args: items, .. } => {
            for item in items {
                visit_evaluated(item, visit);
            }
        }
        E::CallableCall { callable, args, .. } => {
            visit_evaluated(callable, visit);
            for arg in args {
                visit_evaluated(arg, visit);
            }
        }
        E::Convert { value: inner, .. }
        | E::CheckRange { value: inner, .. }
        | E::Negate { value: inner, .. }
        | E::Signal {
            condition: inner, ..
        }
        | E::ClassOf { object: inner, .. }
        | E::InstanceOf { value: inner, .. }
        | E::InstanceOfLimited { value: inner, .. }
        | E::Cast { value: inner, .. }
        | E::CheckUnion { value: inner, .. }
        | E::AccessorCall {
            receiver: inner, ..
        } => visit_evaluated(inner, visit),
        E::MakeObject { class, fields, .. } => {
            visit_evaluated(class, visit);
            for field in fields {
                visit_evaluated(&field.value, visit);
            }
        }
        E::MakeRuntimeClass {
            class,
            init_args,
            candidates,
            ..
        } => {
            visit_evaluated(class, visit);
            for arg in init_args {
                visit_evaluated(&arg.value, visit);
            }
            for field in candidates.iter().flat_map(|candidate| &candidate.defaults) {
                visit_evaluated(&field.value, visit);
            }
        }
        E::SlotWrite {
            receiver, value, ..
        } => {
            visit_evaluated(receiver, visit);
            visit_evaluated(value, visit);
        }
        E::AssignLocal { value, .. } | E::AssignCapture { value, .. } => {
            visit_evaluated(value, visit)
        }
        E::Loop { test, body, .. } => {
            visit_evaluated(test, visit);
            visit_evaluated_block(body, visit);
        }
        E::Binary { lhs, rhs, .. }
        | E::Compare { lhs, rhs, .. }
        | E::MixedCompare { lhs, rhs, .. }
        | E::ValueEqual { lhs, rhs, .. }
        | E::Identical { lhs, rhs, .. } => {
            visit_evaluated(lhs, visit);
            visit_evaluated(rhs, visit);
        }
        E::If {
            condition,
            then_branch,
            else_branch,
            ..
        } => {
            visit_evaluated(condition, visit);
            visit_evaluated(then_branch, visit);
            visit_evaluated(else_branch, visit);
        }
        E::Discard { value, .. } => visit_evaluated(value, visit),
        E::Handle { body, restart, .. } => {
            visit_evaluated(body, visit);
            if let Some(guard) = &restart.guard {
                visit_evaluated(guard, visit);
            }
            visit_evaluated(&restart.body, visit);
        }
        E::Block { body, cleanup, .. } => {
            visit_evaluated_block(body, visit);
            if let Some(cleanup) = cleanup {
                visit_evaluated_block(cleanup, visit);
            }
        }
        E::Closure { .. }
        | E::ConstI64 { .. }
        | E::ConstF64 { .. }
        | E::Const32 { .. }
        | E::ConstBool { .. }
        | E::ConstChar { .. }
        | E::StringLiteral { .. }
        | E::SymbolLiteral { .. }
        | E::Local { .. }
        | E::Capture { .. }
        | E::ConstantRef { .. }
        | E::SlotDefault { .. }
        | E::ClassObject { .. }
        | E::TypeObject { .. }
        | E::KnownCallable { .. }
        | E::GenericFunctionObject { .. }
        | E::Error { .. } => {}
    }
    visit(expr);
}

fn visit_evaluated_block(block: &Block, visit: &mut impl FnMut(&Expr)) {
    for statement in &block.statements {
        match statement {
            Statement::Let(binding) => visit_evaluated(&binding.value, visit),
            Statement::Expr(expr) => visit_evaluated(expr, visit),
        }
    }
    visit_evaluated(&block.result, visit);
}

/// An expression producing no values, as a conditional without a default
/// body does when no test is true.
fn no_values(span: Span) -> Expr {
    Expr::Values {
        values: Vec::new(),
        result_kinds: Vec::new(),
        span,
    }
}

/// The results to lower `expr` to where its values are discarded, as in a
/// statement: none for a conditional, `|` or a handle, which then discards
/// each arm's values, so the arms need not agree, and lowers each arm the
/// same way; none for a call, so a call through an untyped `<function>`
/// takes none of whatever its callee returns, none included; no
/// expectation for anything else, whose values are dropped as they are.
/// Only these forms take the empty expectation, since elsewhere it means
/// the expression must produce no values, which would, say, type a
/// block's exit as taking none.
fn effect_expectation(expr: &ast::Expr) -> Option<&'static [ValueKind]> {
    matches!(
        expr,
        ast::Expr::If { .. }
            | ast::Expr::Or { .. }
            | ast::Expr::Call { .. }
            | ast::Expr::ValueCall { .. }
            | ast::Expr::Case { .. }
            | ast::Expr::Select { .. }
            | ast::Expr::Handle { .. }
    )
    .then_some(&[])
}

/// Evaluates `expr` for its effects and produces no values.
fn discard_values(lowering: &Lowering, expr: Expr) -> Expr {
    if lowering.expr_kinds(&expr).is_empty() {
        return expr;
    }
    Expr::Discard {
        span: expr.span(),
        value: Box::new(expr),
    }
}

fn scalar_result_kind(kinds: &[ValueKind]) -> ValueKind {
    match kinds {
        [kind] => *kind,
        _ => ValueKind::Error,
    }
}

fn provisional_open_result_kinds() -> Vec<ValueKind> {
    vec![ValueKind::I64]
}

fn result_kinds_contain_error(kinds: &[ValueKind]) -> bool {
    kinds.iter().any(|kind| matches!(kind, ValueKind::Error))
}

#[derive(Clone, Debug)]
struct ConstantSymbol {
    name: String,
    id: ConstantId,
    kind: ValueKind,
    callable_signature: Option<CallableSignature>,
    annotation: Option<ValueKind>,
    /// The range a `limited(<integer>, ...)` annotation declares, which
    /// the initializer is checked against.
    range: Option<IntRange>,
    span: Span,
}

#[derive(Clone, Debug)]
struct GenericSymbol {
    name: String,
    id: GenericFunctionId,
    param_kinds: Vec<GenericParamKind>,
    param_ranges: Vec<Option<IntRange>>,
    return_kinds: Vec<ValueKind>,
    return_callable_sigs: Vec<Option<CallableSignature>>,
    return_ranges: Vec<Option<IntRange>>,
    return_annotation: Option<Vec<ValueKind>>,
    dispatch_param: usize,
    span: Span,
}

impl GenericSymbol {
    fn arity(&self) -> usize {
        self.param_kinds.len()
    }
}

/// How one result of a call through a `<callable>` value, or of a body, is
/// checked back to the kind its consumer relies on.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum CallableResultCheck {
    /// The value's register type establishes the kind: once lowering has
    /// unboxed it, for a callable value's number or boolean result.
    Trusted(ValueKind),
    /// An `<integer>` result is converted, with a range check, to a limited
    /// integer.
    Convert(NumericKind),
    /// An object result is cast to the class.
    Cast(ClassId),
    /// An object result is checked against the union.
    Union(UnionId),
    /// An `<integer>` result is checked to be in the range.
    Range(IntRange),
    /// A value of kind `from` is cast, as a declaration narrows it, to the
    /// class, and then checked to be in the range when it is limited.
    Narrow {
        from: ValueKind,
        class: ClassId,
        range: Option<IntRange>,
    },
}

impl CallableResultCheck {
    /// Returns the kind the call itself produces, before the check.
    fn wire_kind(&self) -> ValueKind {
        match *self {
            Self::Trusted(kind) => kind,
            Self::Convert(_) | Self::Range(_) => ValueKind::I64,
            Self::Cast(_) => ValueKind::Object(OBJECT_CLASS_ID),
            Self::Union(_) => ValueKind::Any,
            Self::Narrow { from, .. } => from,
        }
    }

    /// Wraps `value`, of [`Self::wire_kind`], in its conversion or cast: an
    /// ordinary check site soft typing records and may later prove.
    fn apply(self, value: Expr, span: Span) -> Expr {
        match self {
            Self::Trusted(_) => value,
            Self::Convert(to) => Expr::Convert {
                site: SiteId::PENDING,
                to,
                value: Box::new(value),
                explicit: false,
                span,
            },
            Self::Cast(class) => Expr::Cast {
                value: Box::new(value),
                class,
                site: SiteId::PENDING,
                explicit: false,
                span,
            },
            Self::Union(union) => Expr::CheckUnion {
                value: Box::new(value),
                union,
                site: SiteId::PENDING,
                span,
            },
            Self::Range(range) => Expr::CheckRange {
                value: Box::new(value),
                range,
                site: SiteId::PENDING,
                explicit: false,
                span,
            },
            Self::Narrow { class, range, .. } => {
                let cast = Self::Cast(class).apply(value, span);
                match range {
                    Some(range) => Self::Range(range).apply(cast, span),
                    None => cast,
                }
            }
        }
    }
}

struct FunctionContext {
    locals: Vec<Local>,
    visible_locals: Vec<bool>,
    capture_sources: Vec<Local>,
    captures: Vec<Capture>,
    active_restarts: Vec<ActiveRestart>,
    /// Definitions of the block exit procedures bound in this body or, for
    /// a closure, an enclosing one.
    exit_definitions: Vec<DefinitionId>,
    /// The `let` locals and parameters, which `:=` may assign.
    assignable: Vec<LocalId>,
    /// Names of the definition's `let` locals and parameters that live in
    /// shared cells ([`ast::shared_local_names`]); closures inherit them.
    shared_names: Vec<String>,
    /// Shared enclosing locals a closure body assigns through its captures.
    assigned_captures: Vec<LocalId>,
    /// Definitions of the `for` loop variables whose bodies are being
    /// lowered, which are bound as `let`s but which `:=` may not assign.
    loop_variables: Vec<DefinitionId>,
    diagnostics: Vec<Diagnostic>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ActiveRestart {
    specializer: ClassId,
    result_kinds: Vec<ValueKind>,
    result_callable_sigs: Vec<Option<CallableSignature>>,
}

impl FunctionContext {
    fn new() -> Self {
        Self {
            locals: Vec::new(),
            visible_locals: Vec::new(),
            capture_sources: Vec::new(),
            captures: Vec::new(),
            active_restarts: Vec::new(),
            exit_definitions: Vec::new(),
            assignable: Vec::new(),
            shared_names: Vec::new(),
            assigned_captures: Vec::new(),
            loop_variables: Vec::new(),
            diagnostics: Vec::new(),
        }
    }

    fn for_closure(capture_sources: Vec<Local>, exit_definitions: Vec<DefinitionId>) -> Self {
        Self {
            locals: Vec::new(),
            visible_locals: Vec::new(),
            capture_sources,
            captures: Vec::new(),
            active_restarts: Vec::new(),
            exit_definitions,
            assignable: Vec::new(),
            shared_names: Vec::new(),
            assigned_captures: Vec::new(),
            loop_variables: Vec::new(),
            diagnostics: Vec::new(),
        }
    }

    /// Whether `target` names a block's exit procedure: the local a `block`
    /// bound it to, or a closure's capture of that local.
    fn is_block_exit(&self, target: &Expr) -> bool {
        let definition = match target {
            Expr::Local { local, .. } => self
                .locals
                .get(local.0 as usize)
                .map(|local| local.definition),
            Expr::Capture { capture, .. } => {
                self.captures.get(capture.0 as usize).and_then(|capture| {
                    self.capture_sources
                        .iter()
                        .find(|source| source.name == capture.name)
                        .map(|source| source.definition)
                })
            }
            _ => None,
        };
        definition.is_some_and(|definition| self.exit_definitions.contains(&definition))
    }

    fn add_local(
        &mut self,
        definition: DefinitionId,
        name: String,
        kind: ValueKind,
        callable_signature: Option<CallableSignature>,
        span: Span,
    ) -> LocalId {
        let id = LocalId(u32::try_from(self.locals.len()).unwrap_or(u32::MAX));
        if name == keywords::UNSUPPLIED {
            self.diagnostics.push(reserved_name(&name, span));
        }
        self.locals.push(Local {
            id,
            definition,
            name,
            kind,
            callable_signature,
            range: None,
            assigned: false,
            shared: false,
            span,
        });
        self.visible_locals.push(true);
        id
    }

    /// Declares that `local` holds only values in `range`; see
    /// [`Local::range`].
    fn limit_local(&mut self, local: LocalId, range: Option<IntRange>) {
        if let Some(local) = self.locals.get_mut(local.0 as usize) {
            local.range = range;
        }
    }

    /// Lets `:=` assign `local`, a `let` local or a parameter, unless it is
    /// a `for` loop variable. It lives in a shared cell when its name is
    /// one of [`Self::shared_names`].
    fn allow_assignment(&mut self, local: LocalId) {
        let loop_variable = self
            .locals
            .get(local.0 as usize)
            .is_some_and(|binding| self.loop_variables.contains(&binding.definition));
        if loop_variable {
            return;
        }
        self.assignable.push(local);
        let shared = self
            .locals
            .get(local.0 as usize)
            .is_some_and(|binding| self.shared_names.contains(&binding.name));
        if let Some(binding) = self.locals.get_mut(local.0 as usize) {
            binding.shared = shared;
        }
    }

    /// Records that `:=` assigns `local`.
    fn note_assignment(&mut self, local: LocalId) {
        if let Some(binding) = self.locals.get_mut(local.0 as usize) {
            binding.assigned = true;
        }
    }

    fn find_local(&self, name: &str) -> Option<LocalId> {
        self.locals
            .iter()
            .enumerate()
            .filter(|(index, _)| self.visible_locals.get(*index).copied().unwrap_or(false))
            .map(|(_, local)| local)
            .find(|local| local.name == name)
            .map(|local| local.id)
    }

    /// Whether `name` is a visible local or an enclosing local this closure
    /// could capture.
    fn binds(&self, name: &str) -> bool {
        self.find_local(name).is_some()
            || self.captures.iter().any(|capture| capture.name == name)
            || self
                .capture_sources
                .iter()
                .any(|source| source.name == name)
    }

    fn visible_local_sources(&self) -> Vec<Local> {
        self.locals
            .iter()
            .enumerate()
            .filter(|(index, _)| self.visible_locals.get(*index).copied().unwrap_or(false))
            .map(|(_, local)| local.clone())
            .collect()
    }

    /// Whether `name` would capture a visible enclosing `<callable>` local.
    /// Whether `name` is a local of this body or one it may capture, which
    /// shadows any module-level definition of the name.
    fn binds_lexically(&self, name: &str) -> bool {
        self.find_local(name).is_some()
            || self.captures.iter().any(|capture| capture.name == name)
            || self
                .capture_sources
                .iter()
                .any(|source| source.name == name)
    }

    fn find_capture_or_add(&mut self, name: &str) -> Option<CaptureId> {
        if let Some(capture) = self.captures.iter().find(|capture| capture.name == name) {
            return Some(capture.id);
        }
        let source = self
            .capture_sources
            .iter()
            .find(|source| source.name == name)?
            .clone();
        let id = CaptureId(u32::try_from(self.captures.len()).unwrap_or(u32::MAX));
        self.captures.push(Capture {
            id,
            source: source.id,
            name: source.name,
            kind: source.kind,
            callable_signature: source.callable_signature,
            range: source.range,
            shared: source.shared,
            span: source.span,
        });
        Some(id)
    }

    fn capture_kind(&self, id: CaptureId) -> ValueKind {
        self.captures
            .get(id.0 as usize)
            .map_or(ValueKind::Error, |capture| capture.kind)
    }

    fn capture_callable_signature(&self, id: CaptureId) -> Option<CallableSignature> {
        self.captures
            .get(id.0 as usize)
            .and_then(|capture| capture.callable_signature.clone())
    }

    fn local_kind(&self, id: LocalId) -> ValueKind {
        self.locals
            .get(id.0 as usize)
            .map_or(ValueKind::Error, |local| local.kind)
    }

    fn local_callable_signature(&self, id: LocalId) -> Option<CallableSignature> {
        self.locals
            .get(id.0 as usize)
            .and_then(|local| local.callable_signature.clone())
    }

    fn refine_local(&mut self, id: LocalId, kind: ValueKind) -> Option<ValueKind> {
        let local = self.locals.get_mut(id.0 as usize)?;
        let previous = local.kind;
        local.kind = kind;
        Some(previous)
    }

    fn scope_start(&self) -> usize {
        self.locals.len()
    }

    fn hide_locals_from(&mut self, start: usize) {
        for visible in self.visible_locals.iter_mut().skip(start) {
            *visible = false;
        }
    }

    fn push_restart(&mut self, restart: ActiveRestart) {
        self.active_restarts.push(restart);
    }

    fn pop_restart(&mut self) {
        self.active_restarts.pop();
    }

    /// Innermost lexically enclosing restart that accepts `class`.
    fn matching_restart(&self, class: ClassId, module: &Lowering) -> Option<ActiveRestart> {
        self.active_restarts
            .iter()
            .rev()
            .find(|restart| module.is_same_or_subclass(class, restart.specializer))
            .cloned()
    }
}

struct Lowering {
    source_file: SourceFileId,
    /// The keyword parameters of each function that takes them, by name.
    keyword_functions: Vec<(String, KeywordSignature)>,
    /// The keyword parameters of each generic that takes them, by name.
    keyword_generics: Vec<(String, KeywordSignature)>,
    host_registry: HostMetaRegistry,
    host_functions: Vec<ResolvedHostFunction>,
    classes: Vec<Class>,
    generics: Vec<GenericFunction>,
    methods: Vec<Method>,
    functions: Vec<FunctionSymbol>,
    closures: Vec<Closure>,
    constants: Vec<Constant>,
    constant_symbols: Vec<ConstantSymbol>,
    generic_symbols: Vec<GenericSymbol>,
    /// Method specializers from the latest complete lowering pass. Method
    /// bodies are lowered one at a time, so `methods` is partial while they
    /// lower; boxed-parameter decisions read this snapshot instead.
    dispatch_specializers: Vec<(GenericFunctionId, Vec<MethodSpecializer>)>,
    /// Built-in numeric generics created so far, in creation order. A
    /// generic is created the first time an operator needs dispatch and
    /// persists across lowering passes; its methods are regenerated with
    /// every pass.
    numeric_generics: Vec<(promotion::NumericOperator, GenericFunctionId)>,
    /// Built-in collection generics created so far, in creation order. A
    /// generic is created the first time a call or a method names it, and
    /// persists across lowering passes; its kernel methods are regenerated
    /// with every pass.
    collection_generics: Vec<(CollectionFunction, GenericFunctionId)>,
    /// How many functions the program defines: the hidden kernel functions
    /// of [`Self::built_in_functions`] follow them, and no call of a name
    /// finds those.
    program_functions: usize,
    /// The hidden kernel functions single-overload built-ins named as
    /// values are, by built-in name, created the first time a value names
    /// one. They persist across lowering passes, since their bodies depend
    /// on nothing the program defines.
    built_in_functions: Vec<(String, Function)>,
    /// The built-in generics built-ins with several overloads are, by
    /// built-in name, created the first time a value, a method or a call
    /// typing cannot resolve names one. Each persists across lowering
    /// passes; its kernel methods are regenerated with every pass.
    built_in_generics: Vec<(String, GenericFunctionId)>,
    /// The generics slots' getters are methods of, by getter name: each
    /// created for its name, or the program's own generic of the name.
    slot_getters: Vec<(String, GenericFunctionId)>,
    /// The kernel library, parsed the first time a definition of it is
    /// needed; see the `library` module.
    library: Option<library::Library>,
    /// The kernel library's functions in the module, by name, created the
    /// first time a call or value names one. Each persists across
    /// lowering passes, and its body is lowered again with every pass
    /// ([`Self::lower_library_functions`]), since it may make closures.
    library_functions: Vec<(String, FunctionId)>,
    /// The library functions' bodies from the latest pass, parallel to
    /// [`Self::library_functions`].
    library_bodies: Vec<Function>,
    /// Whether the code being lowered is the kernel library's, which sees
    /// no definition of the program, only the kernel's.
    kernel_scope: bool,
    /// The names of the generics the program's own methods join, in
    /// source order, a name once for each method.
    program_method_names: Vec<String>,
    /// What the passes so far found assigned to each untyped `let` local,
    /// by its binding's span; see [`UntypedAssignments`]. A local's kind is
    /// the join of its initializer's and this.
    untyped_assigned: BTreeMap<(usize, usize), UntypedAssignments>,
    /// The untyped `let` locals this pass has bound, by binding span, so an
    /// assignment can tell one from a local that declares its type.
    untyped_lets: BTreeSet<(usize, usize)>,
    /// What this pass assigns to each untyped `let` local.
    untyped_seen: BTreeMap<(usize, usize), UntypedAssignments>,
    /// Whether this pass assigned some untyped `let` local a value its kind
    /// does not hold, so another pass must widen it.
    untyped_widened: bool,
    /// The union types declarations name, by [`UnionId`]; see
    /// [`Module::unions`]. Resolving a type interns its union here, and
    /// type resolution only reads the lowering otherwise.
    unions: core::cell::RefCell<Vec<TypeObject>>,
    diagnostics: Vec<Diagnostic>,
}

/// The values assigned to an untyped `let` local, as lowering sees them.
///
/// As in Dylan, a `let` that declares no type binds an `<object>`: any
/// value may be assigned to it. Its representation is the narrowest that
/// holds every value bound to it, its initializer's and each assignment's,
/// which the module's lowering passes find as a fixpoint, so an integer
/// counter stays an unboxed `<integer>` and an accumulator that starts as
/// `#f` holds an `<object>`. Soft typing still tracks the value each
/// assignment stores.
#[derive(Clone, Debug, Eq, PartialEq)]
struct UntypedAssignments {
    /// The join of the assigned values' kinds.
    kind: ValueKind,
    /// Whether some assigned callable's signature differs from the
    /// local's, so the local holds untyped callables.
    unsigned: bool,
}

impl Lowering {
    fn new(
        module: &ast::Module,
        registry: &HostMetaRegistry,
        keyword_functions: Vec<(String, KeywordSignature)>,
        keyword_generics: Vec<(String, KeywordSignature)>,
    ) -> Self {
        let mut lowering = Self {
            source_file: module.source_file,
            keyword_functions,
            keyword_generics,
            host_registry: registry.clone(),
            host_functions: Vec::new(),
            classes: Vec::new(),
            generics: Vec::new(),
            methods: Vec::new(),
            functions: Vec::new(),
            closures: Vec::new(),
            constants: Vec::new(),
            constant_symbols: Vec::new(),
            generic_symbols: Vec::new(),
            dispatch_specializers: Vec::new(),
            numeric_generics: Vec::new(),
            collection_generics: Vec::new(),
            program_functions: module.functions.len(),
            built_in_functions: Vec::new(),
            built_in_generics: Vec::new(),
            slot_getters: Vec::new(),
            library: None,
            library_functions: Vec::new(),
            library_bodies: Vec::new(),
            kernel_scope: false,
            program_method_names: module
                .methods
                .iter()
                .map(|method| method.name.clone())
                .collect(),
            untyped_assigned: BTreeMap::new(),
            untyped_lets: BTreeSet::new(),
            untyped_seen: BTreeMap::new(),
            untyped_widened: false,
            unions: core::cell::RefCell::new(Vec::new()),
            diagnostics: module.diagnostics.clone(),
        };
        lowering.collect_classes(module);
        lowering.collect_host_functions();
        lowering.collect_generics(module);
        lowering.collect_functions(module);
        lowering.collect_generic_keywords();
        lowering.collect_constant_symbols(module);
        lowering.mark_slot_defaults(module);
        lowering.finalize_classes();
        lowering.collect_slot_setter_generics();
        lowering.collect_slot_getter_generics();
        lowering.check_host_function_conflicts();
        lowering
    }

    fn lower_module(&mut self, module: &ast::Module) -> Module {
        let diagnostic_len = self.diagnostics.len();
        let closure_len = self.closures.len();
        self.infer_open_result_signatures(module, diagnostic_len, closure_len);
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
        self.check_ambiguous_generic_methods();
        // After the methods, so a default's or an initializer's sends find
        // them, and before the code whose `make`s take the defaults.
        self.lower_slot_defaults(module);
        self.lower_constants(module);
        self.report_constant_cycles();

        let mut functions = module
            .functions
            .iter()
            .enumerate()
            .map(|(index, function)| {
                self.lower_function(
                    FunctionId(u32::try_from(index).unwrap_or(u32::MAX)),
                    function,
                )
            })
            .collect::<Vec<_>>();
        self.lower_library_functions();
        // The hidden kernel functions, the values built-ins named as values
        // are and the kernel library's, follow, in the order their ids were
        // given.
        let mut kernel = self
            .built_in_functions
            .iter()
            .map(|(_, function)| function.clone())
            .chain(self.library_bodies.iter().cloned())
            .collect::<Vec<_>>();
        kernel.sort_by_key(|function| function.id.0);
        functions.extend(kernel);

        let mut lowered = Module {
            source_file: module.source_file,
            classes: self.classes.clone(),
            generics: self.generics.clone(),
            methods: self.methods.clone(),
            functions,
            closures: self.closures.clone(),
            constants: self.constants.clone(),
            host_functions: self.host_functions.clone(),
            unions: self.unions.borrow().clone(),
            diagnostics: self.diagnostics.clone(),
        };
        check_collection_method_overrides(&mut lowered);
        check_slot_getter_overrides(&mut lowered);
        // A keyword's default function restates its owner's parameter types,
        // so a problem with one is found once per default: report it once.
        let mut seen = Vec::with_capacity(lowered.diagnostics.len());
        lowered.diagnostics.retain(|diagnostic| {
            let first = !seen.contains(diagnostic);
            if first {
                seen.push(diagnostic.clone());
            }
            first
        });
        // Numbered once the bodies are final, so the result-inference
        // fixpoint above cannot shift them.
        assign_check_sites(&mut lowered);
        lowered
    }

    /// Whether an untyped `let` bound at `span` is tracked by that span
    /// ([`UntypedAssignments`]). Only a binding with a source position of
    /// its own is: the kernel library's code keeps none, so its spans
    /// cannot tell its locals apart. It is written so each untyped local
    /// keeps its initializer's kind, and an assignment of another kind is
    /// checked against it.
    const fn tracks_untyped_let(&self, span: Span) -> bool {
        !self.kernel_scope && span.start < span.end
    }

    fn lower_method(&mut self, id: MethodId, method: &ast::Method) -> Method {
        let mut ctx = FunctionContext::new();
        ctx.shared_names = ast::shared_local_names(&method.body);
        // A method may be the first to name a built-in collection generic,
        // or the generic a built-in function with several overloads is.
        let _ = self.collection_generic_named(&method.name);
        let _ = self.built_in_generic_named(&method.name);
        let _ = self.slot_getter_named(&method.name);
        // A kernel generic the compiler's own code made, as `c[k]` makes
        // `element`, is no method's generic where a function, constant or
        // host function of the program takes its name.
        let generic_symbol = self
            .resolve_generic(&method.name)
            .filter(|symbol| {
                !self.is_kernel_generic(symbol.id)
                    || (self.resolve_function(&method.name).is_none()
                        && self.resolve_host_function(&method.name).is_none()
                        && self.resolve_constant(&method.name).is_none())
            })
            .cloned();
        let generic = generic_symbol
            .as_ref()
            .map(|symbol| symbol.id)
            .unwrap_or_else(|| {
                self.diagnostics.push(
                    Diagnostic::error(method.span, DiagnosticCode::UnresolvedGeneric)
                        .with_arg(DiagnosticArg::text("generic", method.name.clone())),
                );
                GenericFunctionId(u32::MAX)
            });
        if let Some(symbol) = &generic_symbol
            && method.params.len() != symbol.arity()
        {
            ctx.diagnostics.push(
                Diagnostic::error(method.span, DiagnosticCode::GenericMethodArityMismatch)
                    .with_arg(DiagnosticArg::text("method", method.name.clone()))
                    .with_arg(DiagnosticArg::unsigned(
                        "expected_count",
                        u64::try_from(symbol.arity()).unwrap_or(u64::MAX),
                    ))
                    .with_arg(DiagnosticArg::unsigned(
                        "actual_count",
                        u64::try_from(method.params.len()).unwrap_or(u64::MAX),
                    )),
            );
        }

        let mut params = Vec::new();
        let mut specializers = Vec::new();
        for (index, param) in method.params.iter().enumerate() {
            if ctx.find_local(&param.name).is_some() {
                ctx.diagnostics.push(
                    Diagnostic::error(param.span, DiagnosticCode::DuplicateLocal)
                        .with_arg(DiagnosticArg::text("name", param.name.clone())),
                );
            }
            let generic_kind = generic_symbol
                .as_ref()
                .and_then(|symbol| symbol.param_kinds.get(index).copied().flatten());
            let generic_range = generic_symbol
                .as_ref()
                .and_then(|symbol| symbol.param_ranges.get(index).copied().flatten());
            // A keyword parameter has its generic's type, and dispatch does
            // not look at it.
            let keyword = generic_symbol
                .as_ref()
                .is_some_and(|symbol| index >= self.keyword_start(&symbol.name, symbol.arity()));
            let (specializer, kind) = if keyword {
                self.method_keyword_kind(&mut ctx, method, param, generic_kind, generic_range)
            } else {
                self.resolve_method_specializer(param, generic_kind, generic_range)
            };
            // A specializer that did not resolve has been reported already.
            if let Some(expected) = generic_kind
                && !keyword
                && kind != ValueKind::Error
                && !self.generic_specializer_matches(expected, specializer)
            {
                ctx.diagnostics.push(
                    Diagnostic::error(
                        param.span,
                        DiagnosticCode::GenericMethodSpecializerTypeMismatch,
                    )
                    .with_arg(DiagnosticArg::text("method", method.name.clone()))
                    .with_arg(DiagnosticArg::unsigned(
                        "argument_index",
                        u64::try_from(index + 1).unwrap_or(u64::MAX),
                    ))
                    .with_arg(DiagnosticArg::text(
                        "actual",
                        self.method_specializer_label(specializer),
                    ))
                    .with_arg(DiagnosticArg::text("expected", self.kind_name(expected))),
                );
            }
            let local = ctx.add_local(
                self.local_definition(method.definition, &param.name),
                param.name.clone(),
                kind,
                None,
                param.span,
            );
            // Every send checks the argument against the generic's range,
            // whether the method restates it, widens it or specializes on
            // `<integer>`, so the body may assume the generic's.
            if kind == ValueKind::I64 {
                ctx.limit_local(local, generic_range);
            }
            ctx.allow_assignment(local);
            params.push(local);
            specializers.push(specializer);
        }
        let param = generic_symbol
            .as_ref()
            .and_then(|symbol| params.get(symbol.dispatch_param))
            .copied()
            .or_else(|| params.first().copied())
            .unwrap_or(LocalId(u32::MAX));
        let specializer = generic_symbol
            .as_ref()
            .and_then(|symbol| specializers.get(symbol.dispatch_param))
            .copied()
            .flatten()
            .or_else(|| specializers.iter().copied().flatten().next())
            .unwrap_or(ClassId(u32::MAX));
        let resolved_results = method
            .return_type
            .as_ref()
            .map(|annotation| self.resolve_result_annotation_detail(annotation));
        let (return_annotation, annotated_callable_sigs, annotated_ranges) = match resolved_results
        {
            Some(resolved) => (
                Some(resolved.kinds),
                Some(resolved.callable_sigs),
                resolved.ranges,
            ),
            None => (None, None, Vec::new()),
        };
        let mut body = self.lower_result_block(
            &mut ctx,
            &method.body,
            return_annotation.as_deref(),
            annotated_callable_sigs.as_deref().unwrap_or_default(),
        );
        if return_annotation.as_deref() == Some(&[]) {
            discard_results(&mut body);
        } else if let Some((expected, sigs)) = match (&return_annotation, &generic_symbol) {
            (Some(kinds), _) => Some((
                kinds.as_slice(),
                annotated_callable_sigs.as_deref().unwrap_or_default(),
            )),
            (None, Some(symbol)) => symbol
                .return_annotation
                .as_deref()
                .map(|kinds| (kinds, symbol.return_callable_sigs.as_slice())),
            (None, None) => None,
        } {
            let result = core::mem::replace(&mut body.result, Expr::Error { span: body.span });
            body.result = self.narrow_results(&mut ctx, result, expected, sigs, "method-result");
        }
        let body_kinds = self.expr_kinds(&body.result);
        let body_callable_sigs = self.expr_result_callable_signatures(&body.result);
        let result_kinds = return_annotation
            .clone()
            .unwrap_or_else(|| body_kinds.clone());
        let result_callable_sigs =
            annotated_callable_sigs.unwrap_or_else(|| body_callable_sigs.clone());
        let mut results_match = true;
        if let Some(expected) = &return_annotation {
            let mismatch = |expected: String, actual: String| {
                Diagnostic::error(body.result.span(), DiagnosticCode::MethodReturnTypeMismatch)
                    .with_arg(DiagnosticArg::text("method", method.name.clone()))
                    .with_arg(DiagnosticArg::text("expected", expected))
                    .with_arg(DiagnosticArg::text("actual", actual))
            };
            if self.result_kinds_match(expected, &body_kinds) {
                let diagnostics = self.callable_results_diagnostics(
                    body.result.span(),
                    &result_callable_sigs,
                    &body_kinds,
                    &body_callable_sigs,
                    mismatch,
                );
                results_match = diagnostics.is_empty();
                ctx.diagnostics.extend(diagnostics);
            } else {
                ctx.diagnostics.push(mismatch(
                    self.result_kinds_name(expected),
                    self.result_kinds_name(&body_kinds),
                ));
            }
        }
        // Every send trusts the generic's declared results, so a method must
        // return what they promise, a typed callable included.
        if let Some(symbol) = &generic_symbol
            && let Some(expected) = &symbol.return_annotation
        {
            let mismatch = |expected: String, actual: String| {
                Diagnostic::error(
                    body.result.span(),
                    DiagnosticCode::GenericMethodResultTypeMismatch,
                )
                .with_arg(DiagnosticArg::text("method", method.name.clone()))
                .with_arg(DiagnosticArg::text("actual", actual))
                .with_arg(DiagnosticArg::text("expected", expected))
            };
            if !self.result_kinds_match(expected, &result_kinds) {
                ctx.diagnostics.push(mismatch(
                    self.result_kinds_name(expected),
                    self.result_kinds_name(&result_kinds),
                ));
            } else if results_match {
                ctx.diagnostics.extend(self.callable_results_diagnostics(
                    body.result.span(),
                    &symbol.return_callable_sigs,
                    &result_kinds,
                    &result_callable_sigs,
                    mismatch,
                ));
                // A declared limited result, `<i32>` or `<u32>` must be
                // within the generic's range too.
                for (index, generic_range) in symbol.return_ranges.iter().enumerate() {
                    let declared = return_annotation
                        .as_ref()
                        .and_then(|kinds| kinds.get(index).copied());
                    let own = annotated_ranges.get(index).copied().flatten().or_else(|| {
                        declared
                            .and_then(NumericKind::of)
                            .filter(|kind| matches!(kind, NumericKind::I32 | NumericKind::U32))
                            .map(integer_range_of)
                    });
                    if let (Some(generic_range), Some(own)) = (generic_range, own)
                        && !generic_range.includes(own)
                    {
                        let own = match declared {
                            Some(kind @ (ValueKind::I32 | ValueKind::U32)) => self.kind_name(kind),
                            _ => limited_type_name(own),
                        };
                        ctx.diagnostics
                            .push(mismatch(limited_type_name(*generic_range), own));
                    }
                }
            }
        }
        // The method checks what it returns against its own limited result
        // types, or else its generic's, which every send trusts.
        let result_ranges = (0..result_kinds.len())
            .map(|index| {
                annotated_ranges.get(index).copied().flatten().or_else(|| {
                    generic_symbol
                        .as_ref()
                        .and_then(|symbol| symbol.return_ranges.get(index).copied().flatten())
                })
            })
            .collect::<Vec<_>>();
        let result_kinds = self.check_result_ranges(
            &mut ctx,
            &mut body,
            &result_kinds,
            &result_callable_sigs,
            &result_ranges,
        );
        self.diagnostics.extend(ctx.diagnostics);
        Method {
            id,
            definition: method.definition,
            generic,
            specializer,
            specializers,
            param,
            params,
            locals: ctx.locals,
            body,
            result_kinds,
            result_ranges,
            return_annotation,
            span: method.span,
            origin: MethodOrigin::Source,
            strict: method.strict,
        }
    }

    fn lower_function(&mut self, id: FunctionId, function: &ast::Function) -> Function {
        let mut ctx = FunctionContext::new();
        ctx.shared_names = ast::shared_local_names(&function.body);
        let mut params = Vec::new();
        let symbol = self.functions.get(id.0 as usize).cloned();

        // A `#rest` parameter is the last, a `<vector>` the call makes.
        for (index, param) in function
            .params
            .iter()
            .chain(function.rest.as_ref())
            .enumerate()
        {
            if ctx.find_local(&param.name).is_some() {
                ctx.diagnostics.push(
                    Diagnostic::error(param.span, DiagnosticCode::DuplicateLocal)
                        .with_arg(DiagnosticArg::text("local", param.name.clone())),
                );
            }
            let kind = symbol
                .as_ref()
                .and_then(|symbol| symbol.param_kinds.get(index))
                .copied()
                .unwrap_or(ValueKind::Error);
            let callable_signature = symbol
                .as_ref()
                .and_then(|symbol| symbol.param_callable_sigs.get(index))
                .cloned()
                .flatten();
            let local = ctx.add_local(
                self.local_definition(function.definition, &param.name),
                param.name.clone(),
                kind,
                callable_signature,
                param.span,
            );
            ctx.limit_local(
                local,
                symbol
                    .as_ref()
                    .and_then(|symbol| symbol.param_ranges.get(index).copied().flatten()),
            );
            ctx.allow_assignment(local);
            params.push(local);
        }

        let return_annotation = symbol
            .as_ref()
            .and_then(|symbol| symbol.return_annotation.clone());
        let annotated_return_callable_sigs = symbol
            .as_ref()
            .map_or_else(Vec::new, |symbol| symbol.return_callable_sigs.clone());
        let mut body = self.lower_result_block(
            &mut ctx,
            &function.body,
            return_annotation.as_deref(),
            &annotated_return_callable_sigs,
        );
        if return_annotation.as_deref() == Some(&[]) {
            discard_results(&mut body);
        } else if let Some(expected) = return_annotation.as_deref() {
            let result = core::mem::replace(&mut body.result, Expr::Error { span: body.span });
            body.result = self.narrow_results(
                &mut ctx,
                result,
                expected,
                &annotated_return_callable_sigs,
                "function-result",
            );
        }
        let body_kinds = self.expr_kinds(&body.result);
        let body_callable_sigs = self.expr_result_callable_signatures(&body.result);
        let result_kinds = return_annotation
            .clone()
            .unwrap_or_else(|| body_kinds.clone());
        let result_callable_sigs = if return_annotation.is_some() {
            annotated_return_callable_sigs
        } else {
            body_callable_sigs.clone()
        };
        if let Some(expected) = &return_annotation {
            let mismatch = |expected: String, actual: String| {
                Diagnostic::error(
                    body.result.span(),
                    DiagnosticCode::FunctionReturnTypeMismatch,
                )
                .with_arg(DiagnosticArg::text("function", function.name.clone()))
                .with_arg(DiagnosticArg::text("expected", expected))
                .with_arg(DiagnosticArg::text("actual", actual))
            };
            if self.result_kinds_match(expected, &body_kinds) {
                ctx.diagnostics.extend(self.callable_results_diagnostics(
                    body.result.span(),
                    &result_callable_sigs,
                    &body_kinds,
                    &body_callable_sigs,
                    mismatch,
                ));
            } else {
                ctx.diagnostics.push(mismatch(
                    self.result_kinds_name(expected),
                    self.result_kinds_name(&body_kinds),
                ));
            }
        }
        if let Some(symbol) = self.functions.get_mut(id.0 as usize)
            && symbol.return_annotation.is_none()
        {
            symbol.return_kinds = result_kinds.clone();
            symbol.return_callable_sigs = result_callable_sigs.clone();
            symbol.return_ranges = vec![None; result_kinds.len()];
        }
        let result_ranges = match (&symbol, &return_annotation) {
            (Some(symbol), Some(_)) => symbol.return_ranges.clone(),
            _ => vec![None; result_kinds.len()],
        };
        let result_kinds = self.check_result_ranges(
            &mut ctx,
            &mut body,
            &result_kinds,
            &result_callable_sigs,
            &result_ranges,
        );
        self.diagnostics.extend(ctx.diagnostics);
        let (param_callable_sigs, param_ranges) = symbol.as_ref().map_or_else(
            || (Vec::new(), Vec::new()),
            |symbol| {
                (
                    symbol.param_callable_sigs.clone(),
                    symbol.param_ranges.clone(),
                )
            },
        );

        Function {
            id,
            definition: function.definition,
            name: function.name.clone(),
            params,
            param_kinds: symbol.map_or_else(Vec::new, |symbol| symbol.param_kinds),
            param_callable_sigs,
            param_ranges,
            locals: ctx.locals,
            body,
            result_kinds,
            result_callable_sigs,
            result_ranges,
            return_annotation,
            entry_checks: Vec::new(),
            keywords: self.keyword_params(self.keyword_functions.iter(), &function.name),
            rest: function.rest.is_some(),
            strict: function.strict,
            kernel: false,
            span: function.span,
        }
    }

    fn lower_block(
        &mut self,
        ctx: &mut FunctionContext,
        block: &ast::Block,
        expected_result: Option<&[ValueKind]>,
    ) -> Block {
        self.lower_result_block(ctx, block, expected_result, &[])
    }

    /// Lowers a function's, method's or closure's body, whose results are
    /// `expected_result` with the callable signatures `expected_sigs`: an
    /// anonymous method it ends with takes its types from the one it
    /// returns as.
    fn lower_result_block(
        &mut self,
        ctx: &mut FunctionContext,
        block: &ast::Block,
        expected_result: Option<&[ValueKind]>,
        expected_sigs: &[Option<CallableSignature>],
    ) -> Block {
        let mut statements = Vec::new();
        for statement in &block.statements {
            let local = match statement {
                ast::Statement::Let(local) => local,
                ast::Statement::Local(methods) => {
                    statements.push(self.lower_local_methods(ctx, methods));
                    continue;
                }
                ast::Statement::Expr(expr) => {
                    // A statement's values are discarded, so the arms of a
                    // conditional or a handle there need not agree.
                    let value =
                        self.lower_expr_expected_results(ctx, expr, effect_expectation(expr));
                    statements.push(Statement::Expr(value));
                    continue;
                }
            };
            match &local.pattern {
                ast::LetPattern::Name(binding) => {
                    let expected_type = binding.type_annotation.as_ref().map(|annotation| {
                        self.resolve_type_annotation_detail_in_context(ctx, annotation)
                    });
                    let expected_kind = expected_type.as_ref().map(|resolved| resolved.kind);
                    let expected_signature = expected_type
                        .as_ref()
                        .and_then(|resolved| resolved.callable_signature.as_ref());
                    let value = self
                        .lower_method_against(ctx, &local.value, expected_signature)
                        .unwrap_or_else(|| match expected_kind {
                            Some(kind) => self.lower_expr_expected_results(
                                ctx,
                                &local.value,
                                Some(core::slice::from_ref(&kind)),
                            ),
                            None => self.lower_expr_expected_results(ctx, &local.value, None),
                        });
                    let value = self.take_values(ctx, value, 1);
                    let actual_kind = self.expr_kind(&value);
                    let actual_callable_signature = self.expr_callable_signature(&value);
                    let actual_kinds = self.expr_kinds(&value);
                    if actual_kinds.len() != 1 {
                        ctx.diagnostics.push(
                            Diagnostic::error(
                                local.value.span(),
                                DiagnosticCode::LocalTypeMismatch,
                            )
                            .with_arg(DiagnosticArg::text("local", binding.name.clone()))
                            .with_arg(DiagnosticArg::text("expected", "1 value"))
                            .with_arg(DiagnosticArg::text(
                                "actual",
                                self.result_kinds_name(&actual_kinds),
                            )),
                        );
                    }
                    let value = match expected_kind {
                        Some(expected) => self.narrow(
                            value,
                            expected,
                            expected_type
                                .as_ref()
                                .and_then(|resolved| resolved.callable_signature.as_ref()),
                        ),
                        None => value,
                    };
                    // A value that did not check has been reported already.
                    if let Some(expected) = expected_kind
                        && actual_kind != ValueKind::Error
                        && !self.kinds_match(expected, self.expr_kind(&value))
                    {
                        ctx.diagnostics.push(
                            Diagnostic::error(
                                local.value.span(),
                                DiagnosticCode::LocalTypeMismatch,
                            )
                            .with_arg(DiagnosticArg::text("local", binding.name.clone()))
                            .with_arg(DiagnosticArg::text("expected", self.kind_name(expected)))
                            .with_arg(DiagnosticArg::text("actual", self.kind_name(actual_kind))),
                        );
                    }
                    if let Some(expected) = expected_type
                        .as_ref()
                        .and_then(|resolved| resolved.callable_signature.as_ref())
                        && actual_kind != ValueKind::Error
                        && !self.callable_signatures_match(
                            Some(expected),
                            actual_callable_signature.as_ref(),
                        )
                    {
                        let diagnostic = self
                            .callable_variance_diagnostic(
                                local.value.span(),
                                expected,
                                actual_callable_signature.as_ref(),
                            )
                            .unwrap_or_else(|| {
                                Diagnostic::error(
                                    local.value.span(),
                                    DiagnosticCode::LocalTypeMismatch,
                                )
                                .with_arg(DiagnosticArg::text("local", binding.name.clone()))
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
                        ctx.diagnostics.push(diagnostic);
                    }
                    let untyped = expected_type.is_none();
                    let local_kind = expected_kind.unwrap_or(actual_kind);
                    let range = expected_type.as_ref().and_then(|resolved| resolved.range);
                    let callable_signature = expected_type
                        .and_then(|resolved| resolved.callable_signature)
                        .or(match actual_kind {
                            ValueKind::Callable => actual_callable_signature,
                            _ => None,
                        });
                    // An untyped `let` holds every value assigned to it.
                    let (local_kind, callable_signature) =
                        if untyped && self.tracks_untyped_let(binding.span) {
                            self.untyped_let_kind(binding.span, local_kind, callable_signature)
                        } else {
                            (local_kind, callable_signature)
                        };
                    let value = self.limit_value(value, local_kind, range);
                    if ctx.find_local(&binding.name).is_some() {
                        ctx.diagnostics.push(
                            Diagnostic::error(binding.span, DiagnosticCode::DuplicateLocal)
                                .with_arg(DiagnosticArg::text("local", binding.name.clone())),
                        );
                    }
                    let id = ctx.add_local(
                        self.local_definition(binding.definition, &binding.name),
                        binding.name.clone(),
                        local_kind,
                        callable_signature,
                        binding.span,
                    );
                    ctx.limit_local(id, range);
                    ctx.allow_assignment(id);
                    statements.push(Statement::Let(Let {
                        local: id,
                        locals: vec![id],
                        value,
                        span: local.span,
                    }));
                }
                ast::LetPattern::Tuple { bindings, .. } => {
                    let expected_kinds = bindings
                        .iter()
                        .map(|binding| {
                            binding.type_annotation.as_ref().map(|annotation| {
                                self.resolve_type_annotation_detail_in_context(ctx, annotation)
                            })
                        })
                        .collect::<Vec<_>>();
                    let expected_results = expected_kinds
                        .iter()
                        .map(|kind| kind.as_ref().map(|resolved| resolved.kind))
                        .collect::<Option<Vec<_>>>();
                    let value = self.lower_expr_expected_results(
                        ctx,
                        &local.value,
                        expected_results.as_deref(),
                    );
                    let actual_kinds = self.expr_kinds(&value);
                    let actual_callable_sigs = self.expr_result_callable_signatures(&value);
                    if bindings.len() != actual_kinds.len()
                        && !result_kinds_contain_error(&actual_kinds)
                    {
                        ctx.diagnostics.push(
                            Diagnostic::error(
                                local.value.span(),
                                DiagnosticCode::LocalTypeMismatch,
                            )
                            .with_arg(DiagnosticArg::text("local", local.name.clone()))
                            .with_arg(DiagnosticArg::text(
                                "expected",
                                format!("{} values", bindings.len()),
                            ))
                            .with_arg(DiagnosticArg::text(
                                "actual",
                                self.result_kinds_name(&actual_kinds),
                            )),
                        );
                    }
                    let mut local_ids = Vec::with_capacity(bindings.len());
                    for (index, binding) in bindings.iter().enumerate() {
                        if ctx.find_local(&binding.name).is_some() {
                            ctx.diagnostics.push(
                                Diagnostic::error(binding.span, DiagnosticCode::DuplicateLocal)
                                    .with_arg(DiagnosticArg::text("local", binding.name.clone())),
                            );
                        }
                        let expected_type = expected_kinds.get(index).cloned().flatten();
                        let expected_kind = expected_type.as_ref().map(|resolved| resolved.kind);
                        let actual_kind =
                            actual_kinds.get(index).copied().unwrap_or(ValueKind::Error);
                        if let Some(expected) = expected_kind
                            && !self.kinds_match(expected, actual_kind)
                            && !self.union_may_hold(expected, actual_kind)
                            && self
                                .implicit_cast_class(
                                    expected,
                                    actual_kind,
                                    expected_type
                                        .as_ref()
                                        .and_then(|resolved| resolved.callable_signature.as_ref()),
                                )
                                .is_none()
                        {
                            ctx.diagnostics.push(
                                Diagnostic::error(
                                    local.value.span(),
                                    DiagnosticCode::LocalTypeMismatch,
                                )
                                .with_arg(DiagnosticArg::text("local", binding.name.clone()))
                                .with_arg(DiagnosticArg::text("expected", self.kind_name(expected)))
                                .with_arg(DiagnosticArg::text(
                                    "actual",
                                    self.kind_name(actual_kind),
                                )),
                            );
                        }
                        let actual_callable_signature =
                            actual_callable_sigs.get(index).cloned().flatten();
                        if let Some(expected) = expected_type
                            .as_ref()
                            .and_then(|resolved| resolved.callable_signature.as_ref())
                            && !self.callable_signatures_match(
                                Some(expected),
                                actual_callable_signature.as_ref(),
                            )
                        {
                            let diagnostic = self
                                .callable_variance_diagnostic(
                                    local.value.span(),
                                    expected,
                                    actual_callable_signature.as_ref(),
                                )
                                .unwrap_or_else(|| {
                                    Diagnostic::error(
                                        local.value.span(),
                                        DiagnosticCode::LocalTypeMismatch,
                                    )
                                    .with_arg(DiagnosticArg::text("local", binding.name.clone()))
                                    .with_arg(DiagnosticArg::text(
                                        "expected",
                                        self.callable_signature_name(expected),
                                    ))
                                    .with_arg(
                                        DiagnosticArg::text(
                                            "actual",
                                            actual_callable_signature.as_ref().map_or_else(
                                                || self.kind_name(actual_kind),
                                                |signature| self.callable_signature_name(signature),
                                            ),
                                        ),
                                    )
                                });
                            ctx.diagnostics.push(diagnostic);
                        }
                        let untyped = expected_type.is_none();
                        let kind = expected_kind.unwrap_or(actual_kind);
                        let range = expected_type.as_ref().and_then(|resolved| resolved.range);
                        let callable_signature = expected_type
                            .and_then(|resolved| resolved.callable_signature)
                            .or(match actual_kind {
                                ValueKind::Callable => actual_callable_signature,
                                _ => None,
                            });
                        // An untyped binding holds every value assigned to it.
                        let (kind, callable_signature) =
                            if untyped && self.tracks_untyped_let(binding.span) {
                                self.untyped_let_kind(binding.span, kind, callable_signature)
                            } else {
                                (kind, callable_signature)
                            };
                        let id = ctx.add_local(
                            self.local_definition(binding.definition, &binding.name),
                            binding.name.clone(),
                            kind,
                            callable_signature,
                            binding.span,
                        );
                        ctx.limit_local(id, range);
                        ctx.allow_assignment(id);
                        local_ids.push(id);
                    }
                    // Each binding checks its own value: one a declaration
                    // narrows is cast, and a limited one is range checked.
                    let checks = actual_kinds
                        .iter()
                        .zip(&expected_kinds)
                        .map(|(kind, resolved)| {
                            let range = resolved.as_ref().and_then(|resolved| resolved.range);
                            let narrow = resolved.as_ref().and_then(|resolved| {
                                (!self.kinds_match(resolved.kind, *kind))
                                    .then(|| {
                                        self.implicit_cast_class(
                                            resolved.kind,
                                            *kind,
                                            resolved.callable_signature.as_ref(),
                                        )
                                    })
                                    .flatten()
                            });
                            let union =
                                resolved.as_ref().and_then(|resolved| match resolved.kind {
                                    ValueKind::Union(union)
                                        if !self.kinds_match(resolved.kind, *kind) =>
                                    {
                                        Some(union)
                                    }
                                    _ => None,
                                });
                            match (narrow, range) {
                                _ if let Some(union) = union => CallableResultCheck::Union(union),
                                (Some(class), range) => CallableResultCheck::Narrow {
                                    from: *kind,
                                    class,
                                    range,
                                },
                                (None, Some(range))
                                    if NumericKind::of(*kind)
                                        .is_some_and(NumericKind::is_integer) =>
                                {
                                    CallableResultCheck::Range(range)
                                }
                                (None, _) => CallableResultCheck::Trusted(*kind),
                            }
                        })
                        .collect::<Vec<_>>();
                    let value = if bindings.len() == actual_kinds.len()
                        && checks
                            .iter()
                            .any(|check| !matches!(check, CallableResultCheck::Trusted(_)))
                        && !result_kinds_contain_error(&actual_kinds)
                    {
                        let kinds = checks
                            .iter()
                            .map(|check| match check {
                                CallableResultCheck::Trusted(kind) => *kind,
                                CallableResultCheck::Narrow { class, .. } => self
                                    .kind_for_builtin_class(*class)
                                    .unwrap_or(ValueKind::Object(*class)),
                                CallableResultCheck::Union(union) => ValueKind::Union(*union),
                                check => check.wire_kind(),
                            })
                            .collect::<Vec<_>>();
                        self.check_values(
                            ctx,
                            value,
                            &checks,
                            &kinds,
                            &actual_callable_sigs,
                            "checked-binding",
                            local.span,
                        )
                    } else {
                        value
                    };
                    let local_id = local_ids.first().copied().unwrap_or(LocalId(u32::MAX));
                    statements.push(Statement::Let(Let {
                        local: local_id,
                        locals: local_ids,
                        value,
                        span: local.span,
                    }));
                }
            }
        }

        Block {
            statements,
            result: match expected_sigs {
                [signature] => self.lower_method_against(ctx, &block.result, signature.as_ref()),
                _ => None,
            }
            .unwrap_or_else(|| {
                self.lower_expr_expected_results(ctx, &block.result, expected_result)
            }),
            span: block.span,
        }
    }

    fn lower_expr(&mut self, ctx: &mut FunctionContext, expr: &ast::Expr) -> Expr {
        self.lower_scalar_expr(ctx, expr, None, "expression")
    }

    fn lower_expr_expected(
        &mut self,
        ctx: &mut FunctionContext,
        expr: &ast::Expr,
        expected_result: Option<ValueKind>,
    ) -> Expr {
        self.lower_scalar_expr(ctx, expr, expected_result, "expression")
    }

    fn lower_scalar_expr(
        &mut self,
        ctx: &mut FunctionContext,
        expr: &ast::Expr,
        expected_result: Option<ValueKind>,
        context: &'static str,
    ) -> Expr {
        let lowered = match expected_result {
            Some(kind) => {
                self.lower_expr_expected_results(ctx, expr, Some(core::slice::from_ref(&kind)))
            }
            None => self.lower_expr_expected_results(ctx, expr, None),
        };
        let lowered = self.take_values(ctx, lowered, 1);
        self.require_scalar_result(ctx, &lowered, expr.span(), context);
        lowered
    }

    /// The first `count` of the values `value` produces, as Dylan keeps
    /// the first where fewer are expected: `value` itself when it produces
    /// no more. The values are bound to temporaries no source name can
    /// reach, so every one is still computed, in order.
    fn take_values(&self, ctx: &mut FunctionContext, value: Expr, count: usize) -> Expr {
        // `values(x)` is `x` where one value is expected.
        let value = match value {
            Expr::Values { mut values, .. } if count == 1 && values.len() == 1 => {
                values.pop().unwrap_or(Expr::Error {
                    span: Span::default(),
                })
            }
            value => value,
        };
        let kinds = self.expr_kinds(&value);
        if kinds.len() <= count || count == 0 || result_kinds_contain_error(&kinds) {
            return value;
        }
        let span = value.span();
        let sigs = self.expr_result_callable_signatures(&value);
        let sig = |index: usize| sigs.get(index).cloned().flatten();
        let scope = ctx.scope_start();
        let temporaries = kinds
            .iter()
            .enumerate()
            .map(|(index, kind)| {
                ctx.add_local(
                    DefinitionId::new(
                        self.source_file,
                        DefinitionKind::Local,
                        "$value",
                        &format!("first-values:{}:{}:{index}", span.start, span.end),
                    ),
                    format!("$value{index}"),
                    *kind,
                    sig(index),
                    span,
                )
            })
            .collect::<Vec<_>>();
        ctx.hide_locals_from(scope);
        let kept = temporaries
            .iter()
            .zip(&kinds)
            .take(count)
            .enumerate()
            .map(|(index, (local, kind))| Expr::Local {
                local: *local,
                result_kind: *kind,
                callable_signature: sig(index),
                span,
            })
            .collect::<Vec<_>>();
        let result = if count == 1 {
            kept.into_iter().next().unwrap_or(Expr::Error { span })
        } else {
            Expr::Values {
                values: kept,
                result_kinds: kinds[..count].to_vec(),
                span,
            }
        };
        Expr::Block {
            exit: None,
            body: Box::new(Block {
                statements: vec![Statement::Let(Let {
                    local: temporaries[0],
                    locals: temporaries,
                    value,
                    span,
                })],
                result,
                span,
            }),
            cleanup: None,
            span,
        }
    }

    fn require_scalar_result(
        &self,
        ctx: &mut FunctionContext,
        expr: &Expr,
        span: Span,
        context: &'static str,
    ) {
        let actual_kinds = self.expr_kinds(expr);
        if actual_kinds.len() == 1 || result_kinds_contain_error(&actual_kinds) {
            return;
        }
        ctx.diagnostics.push(
            Diagnostic::error(span, DiagnosticCode::ScalarResultArityMismatch)
                .with_arg(DiagnosticArg::text("context", context))
                .with_arg(DiagnosticArg::text(
                    "actual",
                    self.result_kinds_name(&actual_kinds),
                )),
        );
    }

    fn lower_expr_expected_results(
        &mut self,
        ctx: &mut FunctionContext,
        expr: &ast::Expr,
        expected_results: Option<&[ValueKind]>,
    ) -> Expr {
        // A declaration of a union expects a boxed `<object>`, which it
        // checks against the union where the value meets it.
        let boxed;
        let expected_results = match expected_results {
            Some(kinds) if kinds.iter().any(|kind| matches!(kind, ValueKind::Union(_))) => {
                boxed = kinds
                    .iter()
                    .map(|kind| match kind {
                        ValueKind::Union(_) => ValueKind::Any,
                        kind => *kind,
                    })
                    .collect::<Vec<_>>();
                Some(boxed.as_slice())
            }
            expected_results => expected_results,
        };
        match expr {
            ast::Expr::Number { value, span, .. } => adapt_literal(
                Expr::ConstI64 {
                    value: *value,
                    span: *span,
                },
                expected_results,
            ),
            ast::Expr::Float { value, span, .. } => adapt_literal(
                Expr::ConstF64 {
                    value: *value,
                    span: *span,
                },
                expected_results,
            ),
            ast::Expr::Number32 { value, span, .. } => Expr::Const32 {
                value: *value,
                span: *span,
            },
            ast::Expr::Bool { value, span, .. } => Expr::ConstBool {
                value: *value,
                span: *span,
            },
            ast::Expr::Character { value, span, .. } => Expr::ConstChar {
                value: *value,
                span: *span,
            },
            ast::Expr::String { value, span, .. } => Expr::StringLiteral {
                value: value.clone(),
                class: self
                    .builtin_value_class(BuiltinValueClass::String)
                    .unwrap_or(ClassId(u32::MAX)),
                span: *span,
            },
            ast::Expr::Symbol { name, span, .. } => Expr::SymbolLiteral {
                name: name.clone(),
                class: self
                    .builtin_value_class(BuiltinValueClass::Symbol)
                    .unwrap_or(ClassId(u32::MAX)),
                span: *span,
            },
            ast::Expr::Vector { elements, span, .. } => Expr::VectorLiteral {
                elements: elements
                    .iter()
                    .map(|element| self.lower_expr(ctx, element))
                    .collect(),
                class: self
                    .builtin_value_class(BuiltinValueClass::Vector)
                    .unwrap_or(ClassId(u32::MAX)),
                span: *span,
            },
            ast::Expr::Function {
                params,
                rest,
                return_type,
                body,
                span,
                ..
            } => self.lower_closure_expr(
                ctx,
                params,
                rest.as_deref(),
                return_type.as_ref(),
                body,
                *span,
                None,
            ),
            // `$unsupplied` is reserved, so it always means the kernel's.
            ast::Expr::Name { name, span, .. } if name == keywords::UNSUPPLIED => {
                self.unsupplied(*span)
            }
            ast::Expr::Name { name, span, .. } => match ctx.find_local(name) {
                Some(local) => Expr::Local {
                    local,
                    result_kind: ctx.local_kind(local),
                    callable_signature: ctx.local_callable_signature(local),
                    span: *span,
                },
                None => match ctx.find_capture_or_add(name) {
                    Some(capture) => Expr::Capture {
                        capture,
                        result_kind: ctx.capture_kind(capture),
                        callable_signature: ctx.capture_callable_signature(capture),
                        span: *span,
                    },
                    None => {
                        // A name may be the first mention of a built-in
                        // collection generic, used as a value.
                        let _ = self.collection_generic_named(name);
                        self.lower_known_name(ctx, name, *span)
                    }
                },
            },
            ast::Expr::ClassName {
                class_name, span, ..
            } => match LimitedInteger::from_name(class_name) {
                Some(limited) => self.lower_type_object(TypeObject::named(limited), *span),
                None => self.lower_class_object(ctx, class_name, *span),
            },
            ast::Expr::TypeLiteral {
                id, target, span, ..
            } => {
                if self.binding_or_definition(ctx, "limited") {
                    return self.lower_shadowed_type_literal(
                        ctx,
                        *id,
                        target,
                        expected_results,
                        *span,
                    );
                }
                self.lower_type_literal(ctx, target, *span)
            }
            ast::Expr::Cast {
                target,
                value,
                span,
                ..
            } => self.lower_cast(ctx, value, target, *span),
            ast::Expr::Call {
                id,
                callee,
                args,
                keywords,
                span,
            } => self.lower_named_call(ctx, *id, callee, args, keywords, expected_results, *span),
            ast::Expr::ValueCall {
                id,
                callee,
                args,
                keywords,
                span,
            } => {
                let target = self.lower_expr(ctx, callee);
                let signatures = self
                    .callable_signature_of(&target)
                    .map(|signature| signature.param_sigs)
                    .unwrap_or_default();
                let args = self.lower_args_against(ctx, args, &signatures);
                self.lower_value_call(
                    ctx,
                    *id,
                    None,
                    target,
                    args,
                    keywords,
                    expected_results,
                    *span,
                )
            }
            ast::Expr::Signal {
                condition, span, ..
            } => self.lower_signal(ctx, condition, expected_results, *span),
            ast::Expr::MakeObject {
                class,
                fields,
                span,
                ..
            } => self.lower_make_object(ctx, class, fields, *span),
            // As in Dylan, `x.f` is `f(x)` and `x.f := v` is
            // `f-setter(v, x)`: a name no class's slot has is called.
            ast::Expr::SlotRead {
                id,
                receiver,
                slot,
                span,
            } if self.calls_for_slot_syntax(ctx, slot) => {
                let call = ast::Expr::Call {
                    id: *id,
                    callee: slot.clone(),
                    args: vec![receiver.as_ref().clone()],
                    keywords: Vec::new(),
                    span: *span,
                };
                self.lower_expr_expected_results(ctx, &call, expected_results)
            }
            ast::Expr::SlotAssign {
                id,
                receiver,
                slot,
                value,
                span,
            } if self.calls_for_slot_syntax(ctx, slot) => {
                let call = ast::Expr::Call {
                    id: *id,
                    callee: slot_setter_name(slot),
                    args: vec![value.as_ref().clone(), receiver.as_ref().clone()],
                    keywords: Vec::new(),
                    span: *span,
                };
                self.lower_expr_expected_results(ctx, &call, expected_results)
            }
            ast::Expr::SlotRead {
                id,
                receiver,
                slot,
                span,
            } => self.lower_slot_read(ctx, *id, receiver, slot, *span),
            ast::Expr::SlotAssign {
                receiver,
                slot,
                value,
                span,
                ..
            } => self.lower_slot_assign(ctx, receiver, slot, value, *span),
            ast::Expr::Binary {
                op, lhs, rhs, span, ..
            } => {
                let (lhs, rhs) = self.lower_numeric_operands(ctx, lhs, rhs);
                let op = BinaryOp::from(*op);
                if op.is_wrapping() {
                    return self.lower_wrapping(ctx, op, lhs, rhs, *span);
                }
                if Self::dispatches_numerically(&[self.expr_kind(&lhs), self.expr_kind(&rhs)]) {
                    return self.numeric_dispatch(
                        promotion::NumericOperator::Arithmetic(op),
                        vec![lhs, rhs],
                        *span,
                    );
                }
                let Some((lhs_kind, rhs_kind)) = self.numeric_operand_kinds(
                    ctx,
                    *span,
                    &lhs,
                    &rhs,
                    DiagnosticCode::ArithmeticOperandTypeMismatch,
                ) else {
                    return Expr::Error { span: *span };
                };
                let kind = match promotion::arithmetic(op, lhs_kind, rhs_kind) {
                    promotion::ArithmeticRule::Promote { kind } => kind,
                    promotion::ArithmeticRule::Undefined => {
                        if lhs_kind.is_integer() && rhs_kind.is_integer() {
                            ctx.diagnostics.push(Diagnostic::error(
                                *span,
                                DiagnosticCode::IntegerDivisionUnsupported,
                            ));
                        }
                        return Expr::Error { span: *span };
                    }
                };
                Expr::Binary {
                    site: None,
                    op,
                    kind,
                    lhs: Box::new(promote_operand(lhs, lhs_kind, kind)),
                    rhs: Box::new(promote_operand(rhs, rhs_kind, kind)),
                    span: *span,
                }
            }
            ast::Expr::UnaryMinus { expr, span, .. } => {
                let value = self.lower_expr_expected(ctx, expr, Some(ValueKind::I64));
                let value_kind = self.expr_kind(&value);
                if Self::dispatches_numerically(&[value_kind]) {
                    return self.numeric_dispatch(
                        promotion::NumericOperator::Negate,
                        vec![value],
                        *span,
                    );
                }
                let Some(kind) = NumericKind::of(value_kind) else {
                    if value_kind != ValueKind::Error {
                        let name = self.kind_name(value_kind);
                        ctx.diagnostics.push(
                            Diagnostic::error(*span, DiagnosticCode::ArithmeticOperandTypeMismatch)
                                .with_arg(DiagnosticArg::text("lhs", name.clone()))
                                .with_arg(DiagnosticArg::text("rhs", name)),
                        );
                    }
                    return Expr::Error { span: *span };
                };
                negate_number(value, kind, *span)
            }
            ast::Expr::Compare {
                op, lhs, rhs, span, ..
            } => {
                let (lhs, rhs) = if *op == ast::CompareOp::Eq {
                    (self.lower_expr(ctx, lhs), self.lower_expr(ctx, rhs))
                } else {
                    self.lower_numeric_operands(ctx, lhs, rhs)
                };
                self.lower_compare(ctx, *op, lhs, rhs, *span)
            }
            ast::Expr::Identical { lhs, rhs, span, .. } => {
                let lhs = self.lower_expr(ctx, lhs);
                let rhs = self.lower_expr(ctx, rhs);
                self.lower_identical(ctx, lhs, rhs, *span)
            }
            ast::Expr::Or {
                id, lhs, rhs, span, ..
            } => self.lower_or(ctx, *id, lhs, rhs, *span, expected_results),
            ast::Expr::If {
                arms,
                else_body,
                span,
                ..
            } => self.lower_conditional(
                ctx,
                Conditional::If,
                &arm_refs(arms),
                else_body.as_deref(),
                *span,
                expected_results,
                None,
            ),
            ast::Expr::Case {
                arms,
                otherwise,
                span,
                ..
            } => self.lower_conditional(
                ctx,
                Conditional::Case,
                &arm_refs(arms),
                otherwise.as_deref(),
                *span,
                expected_results,
                None,
            ),
            ast::Expr::Select {
                id,
                target,
                test,
                arms,
                otherwise,
                span,
            } => self.lower_select(
                ctx,
                *id,
                target,
                test.as_deref(),
                arms,
                otherwise.as_deref(),
                *span,
                expected_results,
            ),
            ast::Expr::Unless {
                condition,
                body,
                span,
                ..
            } => {
                let condition = self.lower_expr(ctx, condition);
                let condition = self.lower_test(condition);
                let body = self.lower_body_expr(ctx, body, None);
                Expr::If {
                    condition: Box::new(condition),
                    refinement: None,
                    then_branch: Box::new(no_values(Span::new(span.end, span.end))),
                    else_branch: Box::new(discard_values(self, body)),
                    span: *span,
                }
            }
            ast::Expr::Assign {
                name,
                name_span,
                value,
                span,
                ..
            } => self.lower_local_assign(ctx, name, *name_span, value, *span),
            ast::Expr::Loop {
                kind,
                test,
                body,
                span,
                ..
            } => self.lower_loop(ctx, *kind, test, body, *span),
            ast::Expr::For {
                clauses,
                body,
                span,
                ..
            } => self.lower_for(ctx, clauses, body, *span),
            ast::Expr::Handle {
                body,
                restart,
                span,
                ..
            } => self.lower_handle(ctx, body, restart, *span, expected_results),
            ast::Expr::Block {
                exit,
                body,
                cleanup,
                span,
                ..
            } => self.lower_block_expr(
                ctx,
                exit.as_ref(),
                body,
                cleanup.as_deref(),
                *span,
                expected_results,
            ),
            ast::Expr::Error { span, .. } => Expr::Error { span: *span },
        }
    }

    /// The operation `make` on the built-in collection class `kind` is.
    const fn collection_maker(kind: BuiltinValueClass) -> Option<Intrinsic> {
        match kind {
            BuiltinValueClass::Vector => Some(Intrinsic::MakeVector),
            BuiltinValueClass::StretchyVector => Some(Intrinsic::MakeStretchyVector),
            BuiltinValueClass::Table => Some(Intrinsic::MakeTable),
            _ => None,
        }
    }
}
