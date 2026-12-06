//! Backend-neutral executable IR lowered from semantic Interloko IR.
//!
//! This module owns the register-shaped executable IR that backends consume. It
//! explicitly does not own syntax parsing, semantic name resolution, runtime
//! object storage, or `execution_tape` bytecode encoding.
//!
//! Registers are [`execution_tape::program::Reg`]s, numbered as the tape
//! function numbers them: r0 is the effect register and a function's inputs
//! come first, from r1.
//!
//! # Typing facts
//!
//! Under the [`Proved`](crate::lower::CodegenPolicy::Proved) codegen policy,
//! lowering acts on what the soft typing pass ([`crate::typing`]) proved
//! about each check site: a proved cast between object registers reuses its
//! operand, a decided `instance?` test is a constant and an `if` on it loses
//! its dead branch, integer arithmetic that cannot overflow and conversions
//! that cannot leave their range drop their checks, a shift count proved in
//! range is not tested, a numeric dispatch whose method typing selected runs
//! that method's operation inline, any other dispatch whose method typing
//! selected calls it through a relinkable link, and a read sem narrowed
//! after a test reuses its register when flow typing narrowed it too. Each change is
//! recorded in [`check_codegen`](crate::lower::Module::check_codegen).
//! Why the facts hold in code that may run under newer code units is in the
//! `facts` submodule's documentation.
//!
//! # Failing checks
//!
//! A runtime type check that fails signals a `<type-error>` rather than
//! trapping. Each check carries the
//! [site](interloko_runtime::control::TypeErrorSite) it signals: its kind
//! (the stable code), the expected type, and its site, which is the typing
//! decision id `typing:<owner>:s<n>` when typing classifies the check.
//! Host-call checks (casts and unboxing) carry it on their
//! instruction, and tape emission builds the failing path around the call,
//! adding only a jump to the passing path. Checks lowering tests itself
//! branch to a [`SignalTypeError`](crate::lower::Instr::SignalTypeError):
//! overflow and shift-count checks already branched to a trap, while a
//! limited-integer conversion now tests the range (three instructions and a
//! branch, where a trapping conversion was one) and an exact float
//! conversion saturates before it compares.
//!
//! A `use-value` restart continues the check with a replacement that
//! passes it: a scalar result's register type is all such a check
//! establishes, and a replacement object is checked again. Proved checks
//! have no failing path, which is why flow typing types a check that may
//! fail by its expected type rather than by its operand.
//!
//! # Failing sends
//!
//! A send that finds no method for its arguments signals a
//! `<no-applicable-method>` rather than trapping. Every such send reaches its
//! generic's dispatcher: the runtime answers a dynamic send, and the
//! generic's closure thunk, with the dispatcher when its table selects
//! nothing, and a linked or inlined send only exists where typing proved a
//! method applies. The dispatcher ends where its last method failed to
//! match, so the passing path is unchanged; there it boxes its arguments
//! into a `<vector>`, makes the condition
//! ([`NoApplicableMethod`](crate::lower::Instr::NoApplicableMethod)) and
//! signals it. A `use-value` restart supplies the send's results, which the
//! dispatcher checks against the generic's declared result types, as an
//! indirect entry checks its arguments, before it returns them.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use execution_tape::program::Reg;

use crate::diagnostic::{Diagnostic, DiagnosticArg, DiagnosticCode};
use crate::identity::DefinitionId;
use crate::runtime as runtime_bridge;
use crate::sem;
use crate::syntax::Span;
use crate::typing;
use interloko_model::condition::TypeErrorKind;
use interloko_model::sealing::ClosedWorld;
use interloko_model::type_object::TypeObject;
use interloko_model::types::IntRange;
use interloko_runtime::RuntimeLayout;
use interloko_runtime::code::{Contracts, DispatchCase, GenericDispatch};
use interloko_runtime::control::{RestartDescriptor, TypeErrorSite};

mod body;
mod callable;
mod dispatch;
mod display;
mod facts;
mod numeric;
mod peephole;
mod reads;
mod runtime_calls;
#[cfg(test)]
mod tests;

pub(crate) use callable::ENTRY_COUNTS_SHAPE;
#[cfg(test)]
use callable::REST_SHAPE;
use callable::{
    BOXED_WIRE, callable_registers_agree, callable_signature_from_sem, collect_known_callable_uses,
    entry_check, entry_target, generic_callable_signature, intern_callable_signature,
    intern_recorded_signatures, keeps_projections, keyword_names, known_callable_sig,
    sem_callable_signature_id, typed_callable, with_keywords,
};
use dispatch::{dispatcher_param_kind, sorted_methods};
pub use display::control_tag_name;
use facts::TypingFacts;
use numeric::{
    is_scalar_value_class, is_unboxed, is_unboxed_number, num32_compare, scalar_concrete_class,
    scalar_kind_for_class,
};
use runtime_calls::restart_descriptor;

/// Whether lowering may act on facts the soft typing pass proved.
///
/// This is a session input of its own, separate from
/// [`crate::typing::TypingConfig`]: the typing configuration only chooses
/// how loudly decisions are reported, and severities never affect lowering.
/// Under [`Self::Proved`], lowering drops or specializes the runtime checks
/// typing proved and records each one in [`Module::check_codegen`]. When
/// typing did not run, there is nothing to act on and `Proved` lowers what
/// `Off` does.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum CodegenPolicy {
    /// Lowering ignores typing facts and keeps every runtime check, so the
    /// generated code is what it would be without typing.
    Off,
    /// Lowering may drop or specialize runtime checks that typing proved.
    /// The default: results and runtime outcome codes are those of `Off`.
    #[default]
    Proved,
}

impl CodegenPolicy {
    /// Every policy, in order of how much lowering acts on.
    pub const ALL: &'static [Self] = &[Self::Off, Self::Proved];

    /// Returns the stable label used in dumps and tools.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Proved => "proved",
        }
    }

    /// Returns the policy whose label ([`Self::as_str`]) is `label`.
    #[must_use]
    pub fn from_label(label: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|policy| policy.as_str() == label)
    }
}

/// What generated code does with a runtime check, compared with lowering
/// that ignores typing facts.
///
/// Lowering already folds checks its own value kinds decide, such as a cast
/// to a superclass of the operand's declared class; those are part of what
/// [`CodegenPolicy::Off`] emits and report [`Self::Kept`]. The other
/// variants name what a proved typing fact changed.
#[non_exhaustive]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum CheckCodegen {
    /// The generated code is what lowering emits without typing facts.
    Kept,
    /// The check is gone: an `instance?` test became a constant (and an
    /// `if` on it lost its dead branch), a cast reuses its operand, a shift
    /// count is not tested, or the check sat in a branch that was dropped.
    Elided,
    /// The operation stays without its check: integer arithmetic that
    /// cannot overflow wraps, and a conversion that cannot leave its range
    /// reinterprets the bits.
    Specialized,
    /// A numeric dispatch whose method typing selected is replaced by that
    /// method's operation: no method selection, indirect call, or
    /// dispatcher.
    Inlined,
    /// A dispatch whose method typing selected calls that method through a
    /// link ([`Instr::LinkedSend`]): no method selection or indirect call.
    /// The runtime repoints the link when newer code is installed, so the
    /// send still reaches the newest method.
    Linked,
    /// A dispatch lowering did not link sends through a guarded link
    /// ([`Instr::GuardedSend`]): an inline cache the runtime fills with the
    /// argument classes it observes and the method they select, starting
    /// from the classes typing expects. A send whose classes differ asks the
    /// runtime, as an unguarded send does. Nothing relies on the guard
    /// holding.
    Guarded,
}

impl CheckCodegen {
    /// Returns the stable label used in dumps and EOP records.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Kept => "kept",
            Self::Elided => "elided",
            Self::Specialized => "specialized",
            Self::Inlined => "inlined",
            Self::Linked => "linked",
            Self::Guarded => "guarded",
        }
    }
}

/// What lowering did with one check site because of a typing fact.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct CheckCodegenRecord {
    /// Definition whose body holds the check.
    pub owner: DefinitionId,
    /// Check site within `owner`.
    pub site: sem::SiteId,
    /// What the generated code does with the check; never
    /// [`CheckCodegen::Kept`].
    pub codegen: CheckCodegen,
}

/// Durable function identifier within a lowered module.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct FunctionId(
    /// Zero-based lowered function index.
    pub u32,
);

/// Durable label identifier within one lowered function.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct LabelId(
    /// Zero-based label index.
    pub u32,
);

/// The boxed entry of a callable value [`Instr::CallableNew`] makes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BoxedEntry {
    /// A closure of this function over the value's captures.
    Function(FunctionId),
    /// The boxed entry of another callable value, which an adapter shares.
    Shared {
        /// The entry, a [`ValueKind::Entry`].
        entry: Reg,
        /// The other value's shape, a `u64`. The entry takes and returns
        /// as many values as it says, so the new value's shape takes its
        /// argument and result counts from it rather than from its own
        /// signature.
        shape: Reg,
    },
}

/// Durable callable signature identifier within a lowered module.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct CallableSigId(
    /// Zero-based callable signature index.
    pub u32,
);

/// Lowered value category.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ValueKind {
    /// Boxed top Interloko value corresponding to source `<object>`.
    Any,
    /// Signed integer value.
    I64,
    /// IEEE 754 binary64 float value.
    F64,
    /// `<i32>` integer value.
    I32,
    /// `<u32>` integer value.
    U32,
    /// IEEE 754 binary32 float value.
    F32,
    /// Unsigned integer value used by runtime metadata.
    U64,
    /// Boolean value used by control-flow conditions.
    Bool,
    /// `<character>`: a Unicode scalar value, held in a `u32` register. It
    /// has its own kind because a `<u32>` integer has the same register
    /// type, and the two box as different classes.
    Char,
    /// `<string-position>`: a byte offset, held in an `i64` register. It has
    /// its own kind because it boxes as its own class, not as an
    /// `<integer>`.
    Position,
    /// Internal direct function reference, optionally tied to a callable signature.
    Function(Option<CallableSigId>),
    /// First-class callable value, optionally tied to a callable signature:
    /// a tape aggregate of the value's typed entry, its boxed entry and its
    /// shape ([`Instr::CallableNew`]).
    Closure(Option<CallableSigId>),
    /// A tape closure: one entry of a callable value, or a restart guard.
    Entry,
    /// Execution aggregate value, used for closure environments.
    Aggregate,
    /// Caught exception reference, bound by a catch target and rethrown.
    Exn,
    /// Runtime object, optionally tied to a statically known nominal class.
    Object(Option<sem::ClassId>),
    /// Class metaobject, optionally tied to the class it represents.
    ClassObject(Option<sem::ClassId>),
    /// Generic-function metaobject, optionally tied to the generic it represents.
    GenericFunctionObject(Option<sem::GenericFunctionId>),
    /// Method metaobject, optionally tied to the method it represents.
    MethodObject(Option<sem::MethodId>),
    /// Slot descriptor metaobject.
    SlotDescriptorObject,
    /// A tape string, such as a keyword's name: not a Loko `<string>`.
    Str,
    /// A tape array, such as the keyword tail of a boxed call.
    Array(ArrayKind),
}

/// What a boxed call through a value of known signature relies on, which
/// the tape knows and checks the call against: whether its boxed entry
/// takes `#rest` arguments in a vector ([`callable::REST_SHAPE`]), and how many
/// results it returns.
#[derive(Copy, Clone, Debug)]
struct KnownCall {
    rest: bool,
    /// The arguments its boxed entry takes, before any `#rest` ones.
    required: usize,
    returned: usize,
}

/// How many arguments a call passes: known to lowering, or counted at run
/// time in an `<integer>` register, as `apply`'s are.
enum ArgumentCount {
    Known(usize),
    Register(Value),
}

impl From<usize> for ArgumentCount {
    fn from(count: usize) -> Self {
        Self::Known(count)
    }
}

impl From<Value> for ArgumentCount {
    fn from(count: Value) -> Self {
        Self::Register(count)
    }
}

/// What a boxed call knows of whether its callee takes keywords; see
/// [`BodyLowering::call_boxed`].
#[derive(Copy, Clone, Debug)]
enum TakesKeywords {
    /// Lowering knows the callee's signature.
    Known(bool),
    /// The callee's shape says, tested at run time.
    Shape,
}

/// The elements of a [`ValueKind::Array`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum ArrayKind {
    /// Tape strings: the keywords a boxed call passes, in source order.
    Str,
    /// Boxed `<object>` values: the values of those keywords.
    Any,
}

impl ArrayKind {
    /// The kind of one element.
    #[must_use]
    pub const fn element(self) -> ValueKind {
        match self {
            Self::Str => ValueKind::Str,
            Self::Any => ValueKind::Any,
        }
    }
}

/// A decode of one string position that two [`Instr::TextCall`]s share, by
/// a slot number unique within the function.
///
/// `s[p]` (or `element(s, p, default:)`) decodes the character at `p` and,
/// in the same step, the position after it. When `next-position(s, p)`
/// follows with nothing in between able to change `s` or `p`, and nothing
/// able to reach it without passing the read, it uses that position instead
/// of decoding again; if the read found no character, it decodes as usual,
/// so it signals as it would have.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum DecodeShare {
    /// The character read keeps its decode in the slot.
    Keeps(u32),
    /// The `next-position` uses the slot's decode.
    Uses(u32),
}

/// What a [`Instr::TextCall`] that rejects its checked argument does.
///
/// The call fails with the check-failed tag; the failure signals
/// `type_error` for the argument and a `use-value` replacement for it, in
/// the argument's register type, is written to the call's own copy of the
/// argument, which the backend makes, and the call is made again. The
/// argument's register itself, which may be a local's, is never written.
/// The operation checks every argument it is given, so any replacement is
/// safe.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextCheck {
    /// The checked argument's kind, which says how to box it for the
    /// condition: a `<character>` is boxed as one, not as the `<u32>` its
    /// register would read as.
    pub kind: ValueKind,
    /// The `<type-error>` a rejection signals.
    pub type_error: Box<TypeErrorSite>,
}

/// Typed call ABI for a first-class callable value.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CallableSignature {
    /// Argument value categories in call order: the required parameters,
    /// then one boxed [`ValueKind::Any`] per keyword.
    pub params: Vec<ValueKind>,
    /// Return value categories in order.
    pub rets: Vec<ValueKind>,
    /// The `#key` parameters the last `keywords.len()` arguments pass, in
    /// declaration order, each the keyword-absent marker
    /// ([`RuntimeOp::KeywordAbsent`]) when the call does not pass it. The
    /// value's typed entry fills defaults and checks the types.
    pub keywords: Vec<CallableKeyword>,
    /// Whether the last of `params` is a `#rest` parameter: the `<vector>`
    /// of the arguments after the required ones, which the caller makes.
    /// Such a value's boxed entry takes every argument in one vector, as
    /// its shape records.
    pub rest: bool,
}

/// One `#key` parameter of a [`CallableSignature`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CallableKeyword {
    /// The keyword, without its colon.
    pub name: String,
    /// The value category the callee declares for it, which its typed
    /// entry checks.
    pub kind: ValueKind,
}

/// A lowered module ready for backend emission.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Module {
    /// Runtime layout required by object host calls.
    pub runtime: RuntimeLayout,
    /// `handle` restart sites, indexed by [`Instr::PushHandler`] descriptors.
    pub restarts: Vec<RestartDescriptor>,
    /// Interned callable signatures used by first-class function values.
    pub call_sigs: Vec<CallableSignature>,
    /// Host-backed functions visible to emitted calls.
    pub host_functions: Vec<HostFunction>,
    /// Lowered functions in [`FunctionId`] order.
    pub functions: Vec<Function>,
    /// Lowered function id for `main`, if present.
    pub main: Option<FunctionId>,
    /// Runtime method selection for each generic, in generic id order;
    /// `None` leaves sends to the generic's dispatcher.
    pub dispatch: Vec<Option<GenericDispatch>>,
    /// The contract of each generic, method and source function, which the
    /// lowered code trusts at its calls; see [`sem::Module::contract`].
    pub contracts: Contracts,
    /// The closed-world assumptions the lowered code relies on: those of
    /// every typing decision it acts on, sealed classes and method sets
    /// with source names, in first-use order. Empty under
    /// [`CodegenPolicy::Off`].
    pub assumptions: Vec<ClosedWorld>,
    /// Every check site a typing fact changed, sorted by owner and site.
    /// Empty under [`CodegenPolicy::Off`]; see [`Self::check_codegen`].
    pub check_codegen: Vec<CheckCodegenRecord>,
}

/// A host-backed function signature lowered to backend value categories.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostFunction {
    /// Registry-local function id.
    pub id: sem::HostFunctionId,
    /// Loko-visible and tape host-symbol name.
    pub name: String,
    /// Parameter categories in call order.
    pub params: Vec<ValueKind>,
    /// Single result category.
    pub ret: ValueKind,
}

impl Module {
    /// Returns a stable, human-readable dump of the lowered module.
    #[must_use]
    pub fn dump(&self) -> String {
        format!("{self}")
    }

    /// Returns a lowered function by id.
    #[must_use]
    pub fn function(&self, id: FunctionId) -> Option<&Function> {
        self.functions.get(id.0 as usize)
    }

    /// Returns a callable signature by id.
    #[must_use]
    pub fn callable_signature(&self, id: CallableSigId) -> Option<&CallableSignature> {
        self.call_sigs.get(id.0 as usize)
    }

    /// Returns what the generated code does with check `site` of `owner`.
    ///
    /// A site no typing fact changed is [`CheckCodegen::Kept`], including
    /// one that has no generated code, such as a check in a constant no
    /// code reads.
    #[must_use]
    pub fn check_codegen(&self, owner: DefinitionId, site: sem::SiteId) -> CheckCodegen {
        self.check_codegen
            .binary_search_by(|record| (record.owner, record.site).cmp(&(owner, site)))
            .ok()
            .and_then(|index| self.check_codegen.get(index))
            .map_or(CheckCodegen::Kept, |record| record.codegen)
    }
}

/// Source role for a lowered function.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum FunctionKind {
    /// A source `define function`.
    Function(sem::FunctionId),
    /// A semantic method, either source-authored or compiler-synthesized.
    Method(sem::MethodId),
    /// A generated runtime dispatcher for a generic function.
    Dispatcher(sem::GenericFunctionId),
    /// A generated closure body that adapts a known callable to the closure ABI.
    CallableThunk {
        /// Known callable wrapped by this thunk.
        callable: sem::KnownCallable,
    },
    /// A source anonymous function expression.
    Closure(sem::ClosureId),
    /// The closure body behind block exit procedures with one signature.
    ///
    /// Its environment holds the exit point's token. It checks the exit point
    /// is still live and throws the values to the block.
    ExitThunk {
        /// Exit procedure signature; parameters are the block's results.
        signature: CallableSigId,
    },
    /// The boxed entry of the callable values whose typed entry is `typed`
    /// (a callable thunk, a closure body or an exit thunk): it takes and
    /// returns values under the boxed callable ABI, checks and unboxes the
    /// arguments, and calls the typed entry's code.
    BoxedEntry {
        /// The function of the typed entry it boxes.
        typed: FunctionId,
    },
    /// Evaluates a constant's initializer, once per turn: the first read of
    /// the constant calls it and keeps the value in the constant's cell.
    ConstantInitializer(sem::ConstantId),
    /// Evaluates a slot's default, at each `make` that takes it.
    SlotDefault {
        /// Class that declares the slot.
        class: sem::ClassId,
        /// The slot's id among that class's direct slots.
        slot: sem::SlotId,
    },
    /// Opens a callable value, an aggregate whose shape only this function's
    /// parameter contract proves to the tape: it returns the value's typed
    /// entry, its boxed entry and its shape.
    CallableParts,
    /// The typed entry of a callable value that came from untyped code into
    /// a binding of `signature`: it boxes the arguments, calls the value's
    /// boxed entry, and checks and unboxes the results.
    Adapter {
        /// The signature the adapted value is called with.
        signature: CallableSigId,
    },
}

/// Runtime host operation emitted by lowered IR.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum RuntimeOp {
    /// Builds a class metaobject from a class id.
    ClassMetaObject,
    /// Reads the class id a class metaobject names.
    ClassMetaId,
    /// Builds a generic-function metaobject from a generic id.
    GenericMetaObject,
    /// Builds a method metaobject from a method id.
    MethodMetaObject,
    /// Builds a slot descriptor metaobject from a class id and slot id.
    SlotDescriptorObject,
    /// Returns a value's runtime class metaobject as `<object>`.
    ObjectClass,
    /// Returns the name of a class metaobject.
    ClassName,
    /// Returns the direct superclass of a class metaobject, or `#f`.
    ClassDirectSuperclass,
    /// Returns a vector of direct slot descriptor metaobjects.
    ClassDirectSlots,
    /// Returns a vector of effective slot descriptor metaobjects.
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
    /// Returns a vector of method metaobjects.
    GenericFunctionMethods,
    /// Returns the generic-function metaobject implemented by a method.
    MethodGenericFunction,
    /// Returns a vector of class metaobjects for a method's specializers.
    MethodSpecializers,
    /// A new constant `<vector>` of a vector's elements from an index on:
    /// the vector a `#rest` parameter takes from a boxed call's arguments.
    VectorTail,
    /// Makes a `<vector>` or `<stretchy-vector>` from its class, size and
    /// fill.
    MakeVector,
    /// Makes an empty `<table>`.
    MakeTable,
    /// Returns a vector's or table's size.
    CollectionSize,
    /// Returns a vector element as `<object>`; an index outside the vector
    /// raises the check-failed tag.
    VectorElement,
    /// Returns a vector element as `<object>`, or a default when the index
    /// is outside the vector.
    VectorElementOr,
    /// Stores a vector element; an index outside the vector or a constant
    /// vector raises the check-failed tag.
    VectorElementSetter,
    /// Adds an element at the end of a `<stretchy-vector>`.
    StretchyAdd,
    /// Returns the value under a key of a `<table>`; a missing key raises
    /// the check-failed tag.
    TableElement,
    /// Returns the value under a key of a `<table>`, or a default.
    TableElementOr,
    /// Stores a value under a key of a `<table>`.
    TableElementSetter,
    /// Returns whether a `<table>` has a key.
    TableKeyExists,
    /// Removes a key's entry from a `<table>`, returning whether it had one.
    TableRemoveKey,
    /// Returns a `<table>`'s iteration version.
    TableVersion,
    /// Returns a `<table>`'s number of entry positions.
    TablePositions,
    /// Returns a `<table>`'s next entry position; a changed version raises
    /// the check-failed tag.
    TableNextPosition,
    /// Returns the value at a `<table>` entry position; an empty position
    /// raises the check-failed tag.
    TablePositionValue,
    /// Returns the key at a `<table>` entry position; an empty position
    /// raises the check-failed tag.
    TablePositionKey,
    /// Returns whether a vector is constant.
    VectorConstant,
    /// Makes a `<pair>` of two boxed values.
    ListPair,
    /// Returns a list's head, or the empty list for the empty list.
    ListHead,
    /// Returns a list's tail, or the empty list for the empty list.
    ListTail,
    /// Stores a pair's head.
    ListHeadSetter,
    /// Stores a pair's tail.
    ListTailSetter,
    /// Returns `#()`, the empty list.
    EmptyList,
    /// Returns `$unsupplied`.
    Unsupplied,
    /// Returns the marker a call through a callable value passes for a
    /// keyword it does not pass, which only the value's entry sees.
    KeywordAbsent,
    /// Returns whether a boxed value is that marker.
    IsKeywordAbsent,
    /// Interns the symbol a tape string names.
    InternSymbol,
    /// Renders a float as literal text.
    FloatToString,
    /// Renders a `<single-float>` as suffixed literal text.
    SingleFloatToString,
    /// Renders an integer in decimal.
    IntegerToString,
    /// Joins two strings into a new string.
    Concatenate,
    /// Tests a value against a type object.
    InstanceOfType,
    /// Builds a `<limited-integer>` type object from whether it has each
    /// bound, the bounds, and the named type it is written as.
    LimitedIntegerType,
    /// Returns a `<limited-integer>`'s base class.
    LimitedIntegerBase,
    /// Returns a `<limited-integer>`'s lower bound as `<object>`, or `#f`.
    LimitedIntegerMin,
    /// Returns a `<limited-integer>`'s upper bound as `<object>`, or `#f`.
    LimitedIntegerMax,
    /// Returns the class a `<subclass-type>` bounds.
    SubclassTypeClass,
    /// Returns a type object's name as Loko writes the type.
    TypeName,
}

/// Condition that compiled Loko code signals with an explicit tape `trap`.
///
/// The tape carries [`LokoTrap::code`] as its trap code; runtime reporting
/// recovers the condition with [`LokoTrap::from_code`]. Failed runtime type
/// checks do not trap: they signal a `<type-error>` (see
/// [`Instr::SignalTypeError`]), and a send that finds no method signals a
/// `<no-applicable-method>` (see [`Instr::NoApplicableMethod`]). The codes
/// those used to trap with, 1 to 4, are retired rather than reused.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum LokoTrap {
    /// `make` on a class value named no class the call can construct: not
    /// the call's static bound nor one of its subclasses.
    MakeClassOutsideBound,
    /// `make` on a class value named a class requiring an init keyword the
    /// call does not pass.
    MakeMissingInitKeyword,
    /// A `for` over a `<string>` found no character at a position it made
    /// itself ([`Instr::StringStep`]): the string's host broke the rule that
    /// a `<string>`'s bytes never change.
    StringStepMissing,
    /// A `<stack-overflow-error>` was resumed: the call that ran out of
    /// stack cannot go on.
    StackOverflowResumed,
}

impl LokoTrap {
    /// Every Loko trap in code order.
    pub const ALL: &'static [Self] = &[
        Self::MakeClassOutsideBound,
        Self::MakeMissingInitKeyword,
        Self::StringStepMissing,
        Self::StackOverflowResumed,
    ];

    /// Returns the tape trap code for this condition.
    #[must_use]
    pub const fn code(self) -> u32 {
        match self {
            Self::MakeClassOutsideBound => 5,
            Self::MakeMissingInitKeyword => 6,
            Self::StringStepMissing => 7,
            Self::StackOverflowResumed => 8,
        }
    }

    /// Returns the condition a tape trap code stands for, if any.
    #[must_use]
    pub const fn from_code(code: u32) -> Option<Self> {
        match code {
            5 => Some(Self::MakeClassOutsideBound),
            6 => Some(Self::MakeMissingInitKeyword),
            7 => Some(Self::StringStepMissing),
            8 => Some(Self::StackOverflowResumed),
            _ => None,
        }
    }

    /// Returns a short human-readable name for this condition.
    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::MakeClassOutsideBound => "make on a class outside the call's bound",
            Self::MakeMissingInitKeyword => "make on a class needing a missing init keyword",
            Self::StringStepMissing => "a string loop found no character at its own position",
            Self::StackOverflowResumed => "a stack overflow's handler returned to the call",
        }
    }

    /// Returns the stable diagnostic code that reports this condition.
    #[must_use]
    pub const fn diagnostic_code(self) -> DiagnosticCode {
        match self {
            Self::MakeClassOutsideBound
            | Self::MakeMissingInitKeyword
            | Self::StringStepMissing
            | Self::StackOverflowResumed => DiagnosticCode::RuntimeTrap,
        }
    }
}

/// Signed 64-bit integer arithmetic that reports overflow instead of wrapping.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum I64ArithOp {
    /// `a + b`.
    Add,
    /// `a - b`.
    Sub,
    /// `a * b`.
    Mul,
}

impl I64ArithOp {
    /// Returns the `execution_tape` mnemonic used in lowered dumps.
    #[must_use]
    pub const fn mnemonic(self) -> &'static str {
        match self {
            Self::Add => "i64.add_ovf",
            Self::Sub => "i64.sub_ovf",
            Self::Mul => "i64.mul_ovf",
        }
    }

    /// Returns the mnemonic of the same operation without its overflow
    /// report, as [`Instr::I64Unchecked`] emits it.
    #[must_use]
    pub const fn unchecked_mnemonic(self) -> &'static str {
        match self {
            Self::Add => "i64.add",
            Self::Sub => "i64.sub",
            Self::Mul => "i64.mul",
        }
    }
}

/// Signed 64-bit bitwise operation; exact on `<integer>`s.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum I64BitOp {
    /// `a & b`.
    And,
    /// `a | b`.
    Or,
    /// `a ^ b`.
    Xor,
}

impl I64BitOp {
    /// Returns the `execution_tape` mnemonic used in lowered dumps.
    #[must_use]
    pub const fn mnemonic(self) -> &'static str {
        match self {
            Self::And => "i64.and",
            Self::Or => "i64.or",
            Self::Xor => "i64.xor",
        }
    }
}

/// Exception tag used by a language control transfer.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum ControlTag {
    /// Transfer to the activation that established a selected handler.
    /// The payload is the binding token and the condition object.
    Restart,
    /// Transfer to a `block` through its exit procedure. The payload is the
    /// exit point's token, then the block's result values.
    Exit(CallableSigId),
    /// Retry a frame with its function's current definition. The payload is
    /// how many more retry regions to cross, then the function to call.
    Retry,
    /// A call past the run's call depth, which the VM throws at the call in
    /// place of a trap. It has no payload.
    StackOverflow,
}

/// One clause of a protected region.
///
/// Every clause binds the caught exception reference as its target's final
/// parameter, so the target can rethrow it unchanged.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Catch {
    /// Catches one control tag; the target receives its payload, then the
    /// exception.
    Tag {
        /// Caught tag.
        tag: ControlTag,
        /// Catch target.
        target: LabelId,
    },
    /// Catches every exception; the target receives only the exception.
    All {
        /// Catch target.
        target: LabelId,
    },
}

/// Two-operand IEEE 754 float operation emitted as one tape instruction.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum F64BinaryOp {
    /// `a + b`.
    Add,
    /// `a - b`.
    Sub,
    /// `a * b`.
    Mul,
    /// `a / b`; division by zero yields an infinity or NaN, never a trap.
    Div,
    /// Truncated remainder with the sign of `a`.
    Rem,
    /// NaN-propagating minimum.
    Min,
    /// NaN-propagating maximum.
    Max,
    /// `f64.pow`: Power (`libm::pow`).
    Pow,
    /// `f64.atan2`: Two-argument arctangent (`libm::atan2`).
    Atan2,
}

impl F64BinaryOp {
    /// Returns the `execution_tape` mnemonic used in lowered dumps.
    #[must_use]
    pub const fn mnemonic(self) -> &'static str {
        match self {
            Self::Add => "f64.add",
            Self::Sub => "f64.sub",
            Self::Mul => "f64.mul",
            Self::Div => "f64.div",
            Self::Rem => "f64.rem",
            Self::Min => "f64.min",
            Self::Max => "f64.max",
            Self::Pow => "f64.pow",
            Self::Atan2 => "f64.atan2",
        }
    }
}

/// One-operand IEEE 754 float operation emitted as one tape instruction.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum F64UnaryOp {
    /// Sign-bit negation.
    Neg,
    /// Sign-bit clear.
    Abs,
    /// Round toward negative infinity.
    Floor,
    /// Round toward positive infinity.
    Ceil,
    /// Round toward zero.
    Trunc,
    /// Round to nearest, ties to even.
    Nearest,
    /// Correctly rounded square root.
    Sqrt,
    /// `f64.exp`: Exponential (`libm::exp`).
    Exp,
    /// `f64.ln`: Natural logarithm (`libm::log`).
    Ln,
    /// `f64.sin`: Sine in radians (`libm::sin`).
    Sin,
    /// `f64.cos`: Cosine in radians (`libm::cos`).
    Cos,
}

impl F64UnaryOp {
    /// Returns the `execution_tape` mnemonic used in lowered dumps.
    #[must_use]
    pub const fn mnemonic(self) -> &'static str {
        match self {
            Self::Neg => "f64.neg",
            Self::Abs => "f64.abs",
            Self::Floor => "f64.floor",
            Self::Ceil => "f64.ceil",
            Self::Trunc => "f64.trunc",
            Self::Nearest => "f64.nearest",
            Self::Sqrt => "f64.sqrt",
            Self::Exp => "f64.exp",
            Self::Ln => "f64.ln",
            Self::Sin => "f64.sin",
            Self::Cos => "f64.cos",
        }
    }
}

/// One-operand instruction of `execution_tape`'s `0xFD` prefix: 32-bit
/// float operations and the conversions to and from 32-bit values.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Num32UnaryOp {
    /// `f32.neg`: Sign-bit negation.
    F32Neg,
    /// `f32.abs`: Sign-bit clear.
    F32Abs,
    /// `f32.floor`: Round toward negative infinity.
    F32Floor,
    /// `f32.ceil`: Round toward positive infinity.
    F32Ceil,
    /// `f32.trunc`: Round toward zero.
    F32Trunc,
    /// `f32.nearest`: Round to nearest, ties to even.
    F32Nearest,
    /// `f32.sqrt`: Correctly rounded square root.
    F32Sqrt,
    /// `f32.exp`: Exponential (`libm::expf`).
    F32Exp,
    /// `f32.ln`: Natural logarithm (`libm::logf`).
    F32Ln,
    /// `f32.sin`: Sine in radians (`libm::sinf`).
    F32Sin,
    /// `f32.cos`: Cosine in radians (`libm::cosf`).
    F32Cos,
    /// `i32.to_i64`: Sign extension; exact.
    I32ToI64,
    /// `u32.to_i64`: Zero extension; exact.
    U32ToI64,
    /// `i64.to_i32_wrap`: Keeps the low 32 bits; lowering emits it only
    /// where typing proved the value fits.
    I64ToI32Wrap,
    /// `i32.to_u32_wrap`: Reinterprets the bits; lowering emits it only
    /// where typing proved the value is not negative.
    I32ToU32Wrap,
    /// `u32.to_i32_wrap`: Reinterprets the bits; lowering emits it only
    /// where typing proved the value is at most `i32::MAX`.
    U32ToI32Wrap,
    /// `f32.to_f64`: Widening; exact.
    F32ToF64,
    /// `f64.to_f32`: Narrowing; rounds to nearest, ties to even.
    F64ToF32,
    /// `f32.to_i32`: Truncation; traps on NaN, infinities and out-of-range values.
    F32ToI32,
    /// `f32.to_u32`: Truncation; traps on NaN, infinities and out-of-range values.
    F32ToU32,
    /// `i32.to_f32`: Rounds to nearest, ties to even.
    I32ToF32,
    /// `u32.to_f32`: Rounds to nearest, ties to even.
    U32ToF32,
    /// `i64.to_f32`: Rounds once to nearest, ties to even.
    I64ToF32,
    /// `i32.to_f64`: Exact.
    I32ToF64,
    /// `u32.to_f64`: Exact.
    U32ToF64,
}

impl Num32UnaryOp {
    /// Returns the `execution_tape` mnemonic used in lowered dumps.
    #[must_use]
    pub const fn mnemonic(self) -> &'static str {
        match self {
            Self::F32Neg => "f32.neg",
            Self::F32Abs => "f32.abs",
            Self::F32Floor => "f32.floor",
            Self::F32Ceil => "f32.ceil",
            Self::F32Trunc => "f32.trunc",
            Self::F32Nearest => "f32.nearest",
            Self::F32Sqrt => "f32.sqrt",
            Self::F32Exp => "f32.exp",
            Self::F32Ln => "f32.ln",
            Self::F32Sin => "f32.sin",
            Self::F32Cos => "f32.cos",
            Self::I32ToI64 => "i32.to_i64",
            Self::U32ToI64 => "u32.to_i64",
            Self::I64ToI32Wrap => "i64.to_i32_wrap",
            Self::I32ToU32Wrap => "i32.to_u32_wrap",
            Self::U32ToI32Wrap => "u32.to_i32_wrap",
            Self::F32ToF64 => "f32.to_f64",
            Self::F64ToF32 => "f64.to_f32",
            Self::F32ToI32 => "f32.to_i32",
            Self::F32ToU32 => "f32.to_u32",
            Self::I32ToF32 => "i32.to_f32",
            Self::U32ToF32 => "u32.to_f32",
            Self::I64ToF32 => "i64.to_f32",
            Self::I32ToF64 => "i32.to_f64",
            Self::U32ToF64 => "u32.to_f64",
        }
    }
}

/// Two-operand `i32`, `u32` or `f32` instruction of `execution_tape`'s
/// `0xFD` prefix. Comparisons write a `bool`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Num32BinaryOp {
    /// `i32.add`: Wrapping addition.
    I32Add,
    /// `i32.sub`: Wrapping subtraction.
    I32Sub,
    /// `i32.mul`: Wrapping multiplication.
    I32Mul,
    /// `i32.and`: Bitwise and.
    I32And,
    /// `i32.or`: Bitwise or.
    I32Or,
    /// `i32.xor`: Bitwise exclusive or.
    I32Xor,
    /// `i32.shl`: Left shift by the count masked to 0..=31.
    I32Shl,
    /// `i32.shr`: Arithmetic right shift by the count masked to 0..=31.
    I32Shr,
    /// `i32.eq`: Equality.
    I32Eq,
    /// `i32.lt`: Less than.
    I32Lt,
    /// `i32.gt`: Greater than.
    I32Gt,
    /// `i32.le`: Less than or equal.
    I32Le,
    /// `i32.ge`: Greater than or equal.
    I32Ge,
    /// `u32.add`: Wrapping addition.
    U32Add,
    /// `u32.sub`: Wrapping subtraction.
    U32Sub,
    /// `u32.mul`: Wrapping multiplication.
    U32Mul,
    /// `u32.and`: Bitwise and.
    U32And,
    /// `u32.or`: Bitwise or.
    U32Or,
    /// `u32.xor`: Bitwise exclusive or.
    U32Xor,
    /// `u32.shl`: Left shift by the count masked to 0..=31.
    U32Shl,
    /// `u32.shr`: Logical right shift by the count masked to 0..=31.
    U32Shr,
    /// `u32.eq`: Equality.
    U32Eq,
    /// `u32.lt`: Less than.
    U32Lt,
    /// `u32.gt`: Greater than.
    U32Gt,
    /// `u32.le`: Less than or equal.
    U32Le,
    /// `u32.ge`: Greater than or equal.
    U32Ge,
    /// `f32.add`: Addition.
    F32Add,
    /// `f32.sub`: Subtraction.
    F32Sub,
    /// `f32.mul`: Multiplication.
    F32Mul,
    /// `f32.div`: Division; never traps.
    F32Div,
    /// `f32.rem`: Truncated remainder with the sign of `a`.
    F32Rem,
    /// `f32.min`: NaN-propagating minimum.
    F32Min,
    /// `f32.max`: NaN-propagating maximum.
    F32Max,
    /// `f32.pow`: Power (`libm::powf`).
    F32Pow,
    /// `f32.atan2`: Two-argument arctangent (`libm::atan2f`).
    F32Atan2,
    /// `f32.eq`: Equality; false for NaN.
    F32Eq,
    /// `f32.ne`: Inequality; true for NaN.
    F32Ne,
    /// `f32.lt`: Less than.
    F32Lt,
    /// `f32.gt`: Greater than.
    F32Gt,
    /// `f32.le`: Less than or equal.
    F32Le,
    /// `f32.ge`: Greater than or equal.
    F32Ge,
}

impl Num32BinaryOp {
    /// Returns the `execution_tape` mnemonic used in lowered dumps.
    #[must_use]
    pub const fn mnemonic(self) -> &'static str {
        match self {
            Self::I32Add => "i32.add",
            Self::I32Sub => "i32.sub",
            Self::I32Mul => "i32.mul",
            Self::I32And => "i32.and",
            Self::I32Or => "i32.or",
            Self::I32Xor => "i32.xor",
            Self::I32Shl => "i32.shl",
            Self::I32Shr => "i32.shr",
            Self::I32Eq => "i32.eq",
            Self::I32Lt => "i32.lt",
            Self::I32Gt => "i32.gt",
            Self::I32Le => "i32.le",
            Self::I32Ge => "i32.ge",
            Self::U32Add => "u32.add",
            Self::U32Sub => "u32.sub",
            Self::U32Mul => "u32.mul",
            Self::U32And => "u32.and",
            Self::U32Or => "u32.or",
            Self::U32Xor => "u32.xor",
            Self::U32Shl => "u32.shl",
            Self::U32Shr => "u32.shr",
            Self::U32Eq => "u32.eq",
            Self::U32Lt => "u32.lt",
            Self::U32Gt => "u32.gt",
            Self::U32Le => "u32.le",
            Self::U32Ge => "u32.ge",
            Self::F32Add => "f32.add",
            Self::F32Sub => "f32.sub",
            Self::F32Mul => "f32.mul",
            Self::F32Div => "f32.div",
            Self::F32Rem => "f32.rem",
            Self::F32Min => "f32.min",
            Self::F32Max => "f32.max",
            Self::F32Pow => "f32.pow",
            Self::F32Atan2 => "f32.atan2",
            Self::F32Eq => "f32.eq",
            Self::F32Ne => "f32.ne",
            Self::F32Lt => "f32.lt",
            Self::F32Gt => "f32.gt",
            Self::F32Le => "f32.le",
            Self::F32Ge => "f32.ge",
        }
    }
}

/// Overflow-reporting `i32` or `u32` arithmetic of `execution_tape`'s
/// `0xFD` prefix.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Num32CheckedOp {
    /// `i32.add_ovf`: Signed addition writing the wrapped result and an overflow flag.
    I32AddOvf,
    /// `i32.sub_ovf`: Signed subtraction writing the wrapped result and an overflow flag.
    I32SubOvf,
    /// `i32.mul_ovf`: Signed multiplication writing the wrapped result and an overflow flag.
    I32MulOvf,
    /// `u32.add_ovf`: Unsigned addition writing the wrapped result and an overflow flag.
    U32AddOvf,
    /// `u32.sub_ovf`: Unsigned subtraction writing the wrapped result and an overflow flag.
    U32SubOvf,
    /// `u32.mul_ovf`: Unsigned multiplication writing the wrapped result and an overflow flag.
    U32MulOvf,
}

impl Num32CheckedOp {
    /// Returns the `execution_tape` mnemonic used in lowered dumps.
    #[must_use]
    pub const fn mnemonic(self) -> &'static str {
        match self {
            Self::I32AddOvf => "i32.add_ovf",
            Self::I32SubOvf => "i32.sub_ovf",
            Self::I32MulOvf => "i32.mul_ovf",
            Self::U32AddOvf => "u32.add_ovf",
            Self::U32SubOvf => "u32.sub_ovf",
            Self::U32MulOvf => "u32.mul_ovf",
        }
    }
}

/// Non-trapping numeric conversion of `execution_tape`'s `0xFD` prefix that
/// writes the converted value and whether the conversion was inexact.
///
/// Integer narrowing keeps the low bits (or reinterprets them) when the value
/// does not fit; float-to-integer conversion writes the saturating
/// truncation and reports NaN, infinities, fractions and out-of-range values
/// as inexact.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ConvertCheckedOp {
    /// `i64.to_i32_ovf`: Narrowing, inexact outside `i32`.
    I64ToI32Ovf,
    /// `i64.to_u32_ovf`: Narrowing, inexact outside `u32`.
    I64ToU32Ovf,
    /// `i32.to_u32_ovf`: Reinterpretation, inexact for negative values.
    I32ToU32Ovf,
    /// `u32.to_i32_ovf`: Reinterpretation, inexact above `i32::MAX`.
    U32ToI32Ovf,
    /// `f32.to_i32_exact`: Inexact unless the float is an integral `i32`.
    F32ToI32Exact,
    /// `f32.to_u32_exact`: Inexact unless the float is an integral `u32`.
    F32ToU32Exact,
    /// `f64.to_i32_exact`: Inexact unless the float is an integral `i32`.
    F64ToI32Exact,
    /// `f64.to_u32_exact`: Inexact unless the float is an integral `u32`.
    F64ToU32Exact,
    /// `f64.to_i64_exact`: Inexact unless the float is an integral `i64`;
    /// `2^63` is inexact.
    F64ToI64Exact,
}

impl ConvertCheckedOp {
    /// Returns the `execution_tape` mnemonic used in lowered dumps.
    #[must_use]
    pub const fn mnemonic(self) -> &'static str {
        match self {
            Self::I64ToI32Ovf => "i64.to_i32_ovf",
            Self::I64ToU32Ovf => "i64.to_u32_ovf",
            Self::I32ToU32Ovf => "i32.to_u32_ovf",
            Self::U32ToI32Ovf => "u32.to_i32_ovf",
            Self::F32ToI32Exact => "f32.to_i32_exact",
            Self::F32ToU32Exact => "f32.to_u32_exact",
            Self::F64ToI32Exact => "f64.to_i32_exact",
            Self::F64ToU32Exact => "f64.to_u32_exact",
            Self::F64ToI64Exact => "f64.to_i64_exact",
        }
    }

    /// The kind of the converted value.
    #[must_use]
    pub const fn result_kind(self) -> ValueKind {
        match self {
            Self::I64ToI32Ovf | Self::U32ToI32Ovf | Self::F32ToI32Exact | Self::F64ToI32Exact => {
                ValueKind::I32
            }
            Self::I64ToU32Ovf | Self::I32ToU32Ovf | Self::F32ToU32Exact | Self::F64ToU32Exact => {
                ValueKind::U32
            }
            Self::F64ToI64Exact => ValueKind::I64,
        }
    }
}

/// A lowered function signature and body.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Function {
    /// Lowered function id.
    pub id: FunctionId,
    /// Human-readable function name.
    pub name: String,
    /// Source role for this lowered function.
    pub kind: FunctionKind,
    /// Function parameters in input-register order.
    pub params: Vec<Param>,
    /// Function return value kind.
    pub ret: ValueKind,
    /// Function return value kinds in order.
    pub rets: Vec<ValueKind>,
    /// Kinds of r1 onward, including every temporary; r0 is the backend effect token.
    pub register_kinds: Vec<ValueKind>,
    /// Source locals assigned to lowered registers.
    pub locals: Vec<Local>,
    /// Lowered instruction stream.
    pub instructions: Vec<Instr>,
    /// Source span for the function-like item.
    pub span: Span,
}

impl Function {
    /// The kind of `register`, or `None` for the effect register r0 and
    /// registers past the function's last.
    #[must_use]
    pub fn register_kind(&self, register: Reg) -> Option<ValueKind> {
        let index = register.0.checked_sub(1)?;
        self.register_kinds
            .get(usize::try_from(index).ok()?)
            .copied()
    }
}

/// A lowered function parameter.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Param {
    /// Source local id when this parameter came from semantic IR.
    pub source: Option<sem::LocalId>,
    /// Parameter name.
    pub name: String,
    /// Parameter value category.
    pub kind: ValueKind,
    /// Input register.
    pub reg: Reg,
}

/// A lowered local assignment.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Local {
    /// Semantic local id.
    pub source: sem::LocalId,
    /// Source local name.
    pub name: String,
    /// Local value category.
    pub kind: ValueKind,
    /// Register holding the local value.
    pub reg: Reg,
}

/// Lowered executable instruction.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Instr {
    /// Label marking a branch target.
    Label {
        /// Label id.
        label: LabelId,
    },
    /// Signed integer constant.
    ConstI64 {
        /// Destination register.
        dst: Reg,
        /// Constant value.
        value: i64,
        /// Source span.
        span: Span,
    },
    /// Float constant.
    ConstF64 {
        /// Destination register.
        dst: Reg,
        /// Constant value, compared by bit pattern.
        value: sem::FloatBits,
        /// Source span.
        span: Span,
    },
    /// `<i32>`, `<u32>` or `<single-float>` constant.
    Const32 {
        /// Destination register.
        dst: Reg,
        /// Constant value; floats compare by bit pattern.
        value: sem::Number32,
        /// Source span.
        span: Span,
    },
    /// One-operand `0xFD` instruction: 32-bit float math or a conversion.
    Num32Unary {
        /// Destination register.
        dst: Reg,
        /// Operation.
        op: Num32UnaryOp,
        /// Operand register.
        src: Reg,
        /// Source span.
        span: Span,
    },
    /// Two-operand `i32`, `u32` or `f32` instruction.
    Num32Binary {
        /// Destination register.
        dst: Reg,
        /// Operation.
        op: Num32BinaryOp,
        /// Left operand register.
        lhs: Reg,
        /// Right operand register.
        rhs: Reg,
        /// Source span.
        span: Span,
    },
    /// 32-bit integer arithmetic writing the wrapped result and whether the
    /// exact result left the type's range.
    Num32Checked {
        /// Destination register for the wrapped result.
        dst: Reg,
        /// Destination `bool` register set when the result overflowed.
        overflow: Reg,
        /// Operation.
        op: Num32CheckedOp,
        /// Left operand register.
        lhs: Reg,
        /// Right operand register.
        rhs: Reg,
        /// Source span.
        span: Span,
    },
    /// Numeric conversion writing the converted value and whether it was
    /// inexact, so a range or exactness check is one branch on the flag.
    ConvertChecked {
        /// Destination register for the converted value.
        dst: Reg,
        /// Destination `bool` register set when the conversion was inexact.
        inexact: Reg,
        /// Operation.
        op: ConvertCheckedOp,
        /// Operand register.
        src: Reg,
        /// Source span.
        span: Span,
    },
    /// Boolean constant.
    ConstBool {
        /// Destination register.
        dst: Reg,
        /// Constant value.
        value: bool,
        /// Source span.
        span: Span,
    },
    /// Runtime string literal.
    StringLiteral {
        /// Destination register.
        dst: Reg,
        /// Decoded string value.
        value: String,
        /// Built-in string class.
        class: sem::ClassId,
        /// Source span.
        span: Span,
    },
    /// Runtime symbol literal.
    SymbolLiteral {
        /// Destination register.
        dst: Reg,
        /// Symbol name.
        name: String,
        /// Built-in symbol class.
        class: sem::ClassId,
        /// Source span.
        span: Span,
    },
    /// Unsigned integer constant.
    ConstU64 {
        /// Destination register.
        dst: Reg,
        /// Constant value.
        value: u64,
        /// Source span.
        span: Span,
    },
    /// Class object constant represented by a runtime class id.
    ConstClass {
        /// Destination register.
        dst: Reg,
        /// Nominal class represented by this value.
        class: sem::ClassId,
        /// Source span.
        span: Span,
    },
    /// Direct function constant.
    ConstFunction {
        /// Destination register.
        dst: Reg,
        /// Source function represented by this value.
        function: FunctionId,
        /// Source span.
        span: Span,
    },
    /// Creates a first-class closure value from a function and captured environment.
    ClosureNew {
        /// Destination register.
        dst: Reg,
        /// Closure body function.
        function: FunctionId,
        /// Captured value registers in environment order.
        captures: Vec<Reg>,
        /// Source span.
        span: Span,
    },
    /// Creates a first-class callable value: an aggregate of its typed
    /// entry, a closure of `typed` over `captures` that takes and returns
    /// values at the value's own signature, its boxed entry, which takes
    /// and returns every value but a callable as a boxed `<object>`, and
    /// `shape`, a hash of the typed entry's signature that an untyped
    /// caller compares its own call's against to call the typed entry
    /// directly.
    CallableNew {
        /// Destination register.
        dst: Reg,
        /// The typed entry's function.
        typed: FunctionId,
        /// The boxed entry.
        boxed: BoxedEntry,
        /// The typed entry's signature shape.
        shape: u64,
        /// Captured value registers in environment order, shared by both
        /// entries.
        captures: Vec<Reg>,
        /// Source span.
        span: Span,
    },
    /// Opens a callable value the tape knows the shape of
    /// ([`FunctionKind::CallableParts`] opens any other): reads its typed
    /// entry, boxed entry and shape into the registers given.
    OpenCallable {
        /// Destination [`ValueKind::Entry`] register of the typed entry.
        typed: Option<Reg>,
        /// Destination [`ValueKind::Entry`] register of the boxed entry.
        boxed: Option<Reg>,
        /// Destination `u64` register of the shape.
        shape: Option<Reg>,
        /// Callable value register.
        callable: Reg,
        /// Source span.
        span: Span,
    },
    /// Reads one value from the current closure environment.
    CaptureGet {
        /// Destination register.
        dst: Reg,
        /// Closure environment aggregate register.
        env: Reg,
        /// Capture index.
        index: usize,
        /// Captured value category.
        kind: ValueKind,
        /// Source span.
        span: Span,
    },
    /// Makes the cell of a [shared](sem::Local::shared) local, holding
    /// `value`; the cell is a runtime object the frame and the closures
    /// capturing the local share.
    CellNew {
        /// Destination register, of kind `Object(None)`.
        dst: Reg,
        /// The local's first value.
        value: Reg,
        /// The local's value category.
        kind: ValueKind,
        /// Source span.
        span: Span,
    },
    /// Reads the value a shared local's cell holds.
    CellGet {
        /// Destination register.
        dst: Reg,
        /// Cell register.
        cell: Reg,
        /// The local's value category.
        kind: ValueKind,
        /// Source span.
        span: Span,
    },
    /// Stores a value in a shared local's cell.
    CellSet {
        /// Cell register.
        cell: Reg,
        /// Stored value.
        value: Reg,
        /// The local's value category.
        kind: ValueKind,
        /// Source span.
        span: Span,
    },
    /// Boxes a concrete value into the top `<object>` runtime value.
    BoxValue {
        /// Destination register.
        dst: Reg,
        /// Source register.
        src: Reg,
        /// Source value category.
        from: ValueKind,
        /// Source span.
        span: Span,
    },
    /// Signed integer arithmetic writing the wrapped result and whether the
    /// exact result overflowed `i64`.
    I64Binary {
        /// Destination register for the wrapped result.
        dst: Reg,
        /// Destination `bool` register set when the result overflowed.
        overflow: Reg,
        /// Arithmetic operator.
        op: I64ArithOp,
        /// Left operand register.
        lhs: Reg,
        /// Right operand register.
        rhs: Reg,
        /// Source span.
        span: Span,
    },
    /// Signed integer arithmetic without an overflow report. Lowering emits
    /// it only where typing proved the exact result fits in `i64`, so it
    /// never wraps.
    I64Unchecked {
        /// Destination register.
        dst: Reg,
        /// Arithmetic operator.
        op: I64ArithOp,
        /// Left operand register.
        lhs: Reg,
        /// Right operand register.
        rhs: Reg,
        /// Source span.
        span: Span,
    },
    /// Signed integer bitwise operation.
    I64Bitwise {
        /// Destination register.
        dst: Reg,
        /// Bitwise operator.
        op: I64BitOp,
        /// Left operand register.
        lhs: Reg,
        /// Right operand register.
        rhs: Reg,
        /// Source span.
        span: Span,
    },
    /// IEEE 754 float arithmetic on two operands.
    F64Binary {
        /// Destination register.
        dst: Reg,
        /// Binary operator.
        op: F64BinaryOp,
        /// Left operand register.
        lhs: Reg,
        /// Right operand register.
        rhs: Reg,
        /// Source span.
        span: Span,
    },
    /// IEEE 754 float operation on one operand.
    F64Unary {
        /// Destination register.
        dst: Reg,
        /// Unary operator.
        op: F64UnaryOp,
        /// Operand register.
        src: Reg,
        /// Source span.
        span: Span,
    },
    /// IEEE 754 float comparison; every comparison with NaN is false.
    F64Compare {
        /// Destination register.
        dst: Reg,
        /// Comparison operator.
        op: sem::CompareOp,
        /// Left operand register.
        lhs: Reg,
        /// Right operand register.
        rhs: Reg,
        /// Source span.
        span: Span,
    },
    /// Calls a runtime float library function.
    FloatCall {
        /// Destination register.
        dst: Reg,
        /// Called function.
        function: sem::FloatFunction,
        /// `f64` argument registers.
        args: Vec<Reg>,
        /// Source span.
        span: Span,
    },
    /// One result of an integer division the runtime host computes
    /// ([`sem::IntegerDivision`]), from a divisor that is neither zero nor
    /// `-1`.
    IntegerCall {
        /// Destination register.
        dst: Reg,
        /// The result computed.
        function: sem::IntegerDivision,
        /// The dividend and divisor registers, `i64`s.
        args: Vec<Reg>,
        /// Source span.
        span: Span,
    },
    /// `base ^ exponent` on `<integer>`s, which the runtime host computes
    /// ([`interloko_runtime::INTEGER_POWER`]) from an exponent that is not
    /// negative, writing the power and whether it overflowed `i64`.
    IntegerPower {
        /// Destination register for the power.
        dst: Reg,
        /// Destination `bool` register set when the power overflowed.
        overflow: Reg,
        /// Base register, an `i64`.
        base: Reg,
        /// Exponent register, an `i64` that is not negative.
        exponent: Reg,
        /// Source span.
        span: Span,
    },
    /// Call of a text operation the runtime host serves
    /// ([`sem::TextFunction`]), such as `digit?`.
    ///
    /// The one lowering seam for text. The tape backend reads a string's
    /// bytes in place of the call for `start-position`, `end-position`,
    /// `s[p]`, `element(s, p, default:)`, `next-position` and
    /// `previous-position`, keeping the call for a position the bytes have
    /// no character at, so code that lowers to these operations, such as a
    /// loop over a string, never makes a host call per character.
    TextCall {
        /// Destination register.
        dst: Reg,
        /// Called operation.
        function: sem::TextFunction,
        /// Argument registers, in the operation's parameter order.
        args: Vec<Reg>,
        /// For an operation that can reject its argument
        /// ([`sem::TextFunction::checked_arg`]), what a rejection signals.
        check: Option<Box<TextCheck>>,
        /// Whether a character read keeps its decode for a later
        /// `next-position` of the same string and position, or this
        /// `next-position` uses one ([`DecodeShare`]). Lowering leaves it
        /// `None`; the peephole pass pairs reads.
        share: Option<DecodeShare>,
        /// Source span.
        span: Span,
    },
    /// One step of a `for` over a `<string>` ([`sem::Intrinsic::StringStep`]):
    /// the character at `position`, which advances past it in place. The
    /// loop made `position` itself, so it always starts a character; the
    /// tape decodes it once and traps ([`LokoTrap::StringStepMissing`]) if
    /// it does not.
    StringStep {
        /// Destination register for the character.
        dst: Reg,
        /// The loop's position register, read and advanced.
        position: Reg,
        /// The `<string>`.
        string: Reg,
        /// Source span.
        span: Span,
    },
    /// IEEE 754 inequality; true when either operand is NaN.
    F64NotEqual {
        /// Destination register.
        dst: Reg,
        /// Left operand register.
        lhs: Reg,
        /// Right operand register.
        rhs: Reg,
        /// Source span.
        span: Span,
    },
    /// Converts an integer to the nearest float, ties to even.
    I64ToF64 {
        /// Destination register.
        dst: Reg,
        /// Integer operand register.
        src: Reg,
        /// Source span.
        span: Span,
    },
    /// Truncates a float toward zero to an integer; traps on NaN, infinities,
    /// and values outside the `i64` range.
    F64ToI64 {
        /// Destination register.
        dst: Reg,
        /// Float operand register.
        src: Reg,
        /// Source span.
        span: Span,
    },
    /// Signed integer comparison.
    I64Compare {
        /// Destination register.
        dst: Reg,
        /// Comparison operator.
        op: sem::CompareOp,
        /// Left operand register.
        lhs: Reg,
        /// Right operand register.
        rhs: Reg,
        /// Source span.
        span: Span,
    },
    /// Runtime value equality.
    ValueEqual {
        /// Destination register.
        dst: Reg,
        /// Left operand register.
        lhs: Reg,
        /// Right operand register.
        rhs: Reg,
        /// Operand value category.
        kind: ValueKind,
        /// Source span.
        span: Span,
    },
    /// Reads a constant's cell: `ready` is `#t` when the cell holds the
    /// constant's value, which then goes to `value` when there is one.
    ConstantRead {
        /// Register for whether the cell holds a value, a `<boolean>`.
        ready: Reg,
        /// Register for the value; `None` for a callable, read with
        /// [`Instr::ConstantGet`] instead.
        value: Option<Reg>,
        /// The constant's cell key.
        key: u64,
        /// Source span.
        span: Span,
    },
    /// Claims a constant's empty cell: `dst` is `#t` once it is marked
    /// initializing, and `#f` when its initializer is already running.
    ConstantClaim {
        /// Destination register, a `<boolean>`.
        dst: Reg,
        /// The constant's cell key, its definition id's raw bits.
        key: u64,
        /// Source span.
        span: Span,
    },
    /// Reads the value a claimed constant's cell holds.
    ConstantGet {
        /// Destination register.
        dst: Reg,
        /// The constant's cell key.
        key: u64,
        /// Source span.
        span: Span,
    },
    /// Stores a constant's value in its cell.
    ConstantSet {
        /// The constant's cell key.
        key: u64,
        /// Value register.
        value: Reg,
        /// Source span.
        span: Span,
    },
    /// Gives up a constant's claim when its initializer did not return.
    ConstantAbandon {
        /// The constant's cell key.
        key: u64,
        /// Source span.
        span: Span,
    },
    /// Identity of two boxed values, `==`.
    Identical {
        /// Destination register.
        dst: Reg,
        /// Left operand register, a boxed `<object>`.
        lhs: Reg,
        /// Right operand register, a boxed `<object>`.
        rhs: Reg,
        /// Whether the boxed values' handles alone decide it: one operand is an instance of a
        /// class whose instances are all native objects (of the program's or the kernel's
        /// condition classes),
        /// which nothing but the same object denotes, and a box of a runtime object is the
        /// same handle every time. Otherwise equal handles are identical, and unequal ones may
        /// still be, such as two metaobjects of one class.
        by_handle: bool,
        /// Source span.
        span: Span,
    },
    /// Ordinary direct call to another lowered function.
    Call {
        /// Destination registers.
        dsts: Vec<Reg>,
        /// Lowered callee function.
        callee: FunctionId,
        /// Argument registers.
        args: Vec<Reg>,
        /// Source span.
        span: Span,
    },
    /// Asks the runtime which function a generic send calls with these
    /// arguments: the selected method of the newest code unit, or that
    /// unit's dispatcher. Either takes the send's arguments unchanged.
    SelectMethod {
        /// Destination function register.
        dst: Reg,
        /// Generic function, by its id in the shared runtime layout.
        generic: sem::GenericFunctionId,
        /// The send's argument registers, in dispatcher parameter kinds.
        args: Vec<Reg>,
        /// Source span.
        span: Span,
    },
    /// A generic send typing proved the argument classes of: a call to the
    /// selected method through the program's link for that method, which the
    /// runtime repoints at the method's newest code on every install. The
    /// method takes the send's arguments and returns its results unchanged.
    LinkedSend {
        /// Destination registers.
        dsts: Vec<Reg>,
        /// The selected method, whose link the send calls through.
        method: sem::MethodId,
        /// The selected method's lowered function, the link's initial
        /// target.
        callee: FunctionId,
        /// The send's argument registers, in dispatcher parameter kinds.
        args: Vec<Reg>,
        /// Source span.
        span: Span,
    },
    /// A generic send through its own guarded link, an inline cache: the
    /// method the guard's keys select when `keys` match them, and otherwise a
    /// miss the runtime answers and caches ([`interloko_runtime::code::SendSite`]).
    /// The link's target and miss path both take the send's arguments and
    /// return its results unchanged.
    GuardedSend {
        /// Destination registers.
        dsts: Vec<Reg>,
        /// Generic function, by its id in the shared runtime layout.
        generic: sem::GenericFunctionId,
        /// `u64` class registers of the arguments the generic dispatches on,
        /// in its dispatch plan's position order.
        keys: Vec<Reg>,
        /// The send's argument registers, in dispatcher parameter kinds.
        args: Vec<Reg>,
        /// The class ids the declared argument types expect at those
        /// positions, and the method they select, which the guard starts
        /// with.
        guess: Option<(Vec<u64>, sem::MethodId)>,
        /// Source span.
        span: Span,
    },
    /// Indirect call through a first-class callable value.
    CallIndirect {
        /// Destination registers.
        dsts: Vec<Reg>,
        /// Callable value register.
        callee: Reg,
        /// Argument registers.
        args: Vec<Reg>,
        /// Argument value categories.
        arg_kinds: Vec<ValueKind>,
        /// Result value categories.
        rets: Vec<ValueKind>,
        /// Source span.
        span: Span,
    },
    /// Runtime object construction with fields already ordered by the class
    /// initialization plan.
    MakeObject {
        /// Destination register.
        dst: Reg,
        /// Nominal class to instantiate.
        class: sem::ClassId,
        /// Field value registers in slot order.
        fields: Vec<Reg>,
        /// Source span.
        span: Span,
    },
    /// Runtime immutable vector construction.
    VectorLiteral {
        /// Destination register.
        dst: Reg,
        /// Boxed element registers in source order.
        elements: Vec<Reg>,
        /// Built-in vector class.
        class: sem::ClassId,
        /// Source span.
        span: Span,
    },
    /// Runtime host call for kernel-provided object/model operations.
    RuntimeCall {
        /// Destination register.
        dst: Reg,
        /// Runtime operation.
        op: RuntimeOp,
        /// Argument registers.
        args: Vec<Reg>,
        /// Result value category.
        kind: ValueKind,
        /// Source span.
        span: Span,
    },
    /// Call through an embedding-provided host function.
    HostCall {
        /// Destination register.
        dst: Reg,
        /// Registry-local host function.
        function: sem::HostFunctionId,
        /// Argument registers.
        args: Vec<Reg>,
        /// Result value category.
        kind: ValueKind,
        /// Source span.
        span: Span,
    },
    /// Runtime slot read.
    ReadSlot {
        /// Destination register.
        dst: Reg,
        /// Receiver object register.
        receiver: Reg,
        /// Statically known receiver class.
        class: sem::ClassId,
        /// Slot to read.
        slot: sem::SlotId,
        /// Slot value category.
        kind: ValueKind,
        /// Source span.
        span: Span,
    },
    /// Runtime native slot write.
    WriteSlot {
        /// Destination register receiving the assigned value.
        dst: Reg,
        /// Receiver object register.
        receiver: Reg,
        /// Assigned value register.
        value: Reg,
        /// Statically known receiver class.
        class: sem::ClassId,
        /// Slot to write.
        slot: sem::SlotId,
        /// Slot value category.
        kind: ValueKind,
        /// Source span.
        span: Span,
    },
    /// Reads an object's runtime class id.
    ClassOf {
        /// Destination register.
        dst: Reg,
        /// Object register.
        object: Reg,
        /// Input kind: a runtime object or a boxed top `<object>` value.
        input: ValueKind,
        /// Source span.
        span: Span,
    },
    /// Runtime checked unboxing of an integer or float from a boxed top
    /// `<object>` value. Unless the value is an instance of `class`, it
    /// signals `type_error`, and a `use-value` restart supplies the
    /// unboxed result.
    UnboxValue {
        /// Destination register.
        dst: Reg,
        /// Boxed value register.
        value: Reg,
        /// Class the boxed value must belong to.
        class: sem::ClassId,
        /// Unboxed result kind, `i64` or `f64`.
        kind: ValueKind,
        /// The `<type-error>` a failed check signals.
        type_error: Box<TypeErrorSite>,
        /// Source span.
        span: Span,
    },
    /// Runtime class membership test.
    InstanceOf {
        /// Destination register.
        dst: Reg,
        /// Tested value register.
        value: Reg,
        /// Tested value kind.
        input: ValueKind,
        /// Target class.
        class: sem::ClassId,
        /// Source span.
        span: Span,
    },
    /// Runtime checked cast from top `<object>` to a nominal object.
    ///
    /// Unless the value is an instance of `class`, it signals `type_error`.
    /// A `use-value` restart supplies a replacement object, which the cast
    /// checks again, signalling again until one passes.
    CastObject {
        /// Destination register.
        dst: Reg,
        /// Cast value register.
        value: Reg,
        /// Cast value kind.
        input: ValueKind,
        /// Target class.
        class: sem::ClassId,
        /// The `<type-error>` a failed check signals.
        type_error: Box<TypeErrorSite>,
        /// Source span.
        span: Span,
    },
    /// Runtime checked cast to a class object naming `bound` or one of its
    /// subclasses, failing as a [`Self::CastObject`] does.
    CastClassObject {
        /// Destination register.
        dst: Reg,
        /// Cast value register.
        value: Reg,
        /// Cast value kind.
        input: ValueKind,
        /// Class the value must name, or name a subclass of.
        bound: sem::ClassId,
        /// The `<type-error>` a failed check signals.
        type_error: Box<TypeErrorSite>,
        /// Source span.
        span: Span,
    },
    /// Loads a tape string constant.
    ConstStr {
        /// Destination [`ValueKind::Str`] register.
        dst: Reg,
        /// The string.
        value: String,
        /// Source span.
        span: Span,
    },
    /// Tape string equality.
    StrEq {
        /// Destination boolean register.
        dst: Reg,
        /// Left operand register.
        lhs: Reg,
        /// Right operand register.
        rhs: Reg,
        /// Source span.
        span: Span,
    },
    /// Makes a tape array of `values`.
    ArrayNew {
        /// Destination [`ValueKind::Array`] register.
        dst: Reg,
        /// The elements' kind.
        kind: ArrayKind,
        /// Element registers, in order.
        values: Vec<Reg>,
        /// Source span.
        span: Span,
    },
    /// Reads a tape array's length, as a `u64`.
    ArrayLen {
        /// Destination `u64` register.
        dst: Reg,
        /// Array register.
        array: Reg,
        /// Source span.
        span: Span,
    },
    /// Reads one element of a tape array; an index outside it traps.
    ArrayGet {
        /// Destination register, of the array's element kind.
        dst: Reg,
        /// Array register.
        array: Reg,
        /// `u64` index register.
        index: Reg,
        /// Source span.
        span: Span,
    },
    /// The bits of `src` at `shift` under `mask`, as an `<integer>`:
    /// `(src >> shift) & mask`, where `mask` leaves the sign bit clear.
    U64Field {
        /// Destination `i64` register.
        dst: Reg,
        /// Source `u64` register.
        src: Reg,
        /// How far to shift right first.
        shift: u32,
        /// The field's bits, after the shift.
        mask: u64,
        /// Source span.
        span: Span,
    },
    /// Unsigned integer bitwise and.
    AndU64 {
        /// Destination register.
        dst: Reg,
        /// Left operand register.
        lhs: Reg,
        /// Right operand register.
        rhs: Reg,
        /// Source span.
        span: Span,
    },
    /// Unsigned integer addition, wrapping.
    AddU64 {
        /// Destination register.
        dst: Reg,
        /// Left operand register.
        lhs: Reg,
        /// Right operand register.
        rhs: Reg,
        /// Source span.
        span: Span,
    },
    /// Unsigned integer equality.
    EqU64 {
        /// Destination register.
        dst: Reg,
        /// Left operand register.
        lhs: Reg,
        /// Right operand register.
        rhs: Reg,
        /// Source span.
        span: Span,
    },
    /// Conditional branch.
    Branch {
        /// Boolean condition register.
        cond: Reg,
        /// Target when `cond` is true.
        then_label: LabelId,
        /// Target when `cond` is false.
        else_label: LabelId,
        /// Source span.
        span: Span,
    },
    /// Unconditional jump.
    Jump {
        /// Target label.
        label: LabelId,
        /// Source span.
        span: Span,
    },
    /// Register-to-register move.
    Move {
        /// Destination register.
        dst: Reg,
        /// Source register.
        src: Reg,
        /// Source span.
        span: Span,
    },
    /// Function return.
    Return {
        /// Return value registers.
        values: Vec<Reg>,
        /// Source span.
        span: Span,
    },
    /// Runtime trap.
    Trap {
        /// Condition being signalled.
        trap: LokoTrap,
        /// Source span.
        span: Span,
    },
    /// Signals the `<type-error>` of a check that failed on `values`, then
    /// continues at `resume` with the value a `use-value` restart supplies
    /// in `dst`. Ends its block.
    ///
    /// Lowering emits this for checks it tests itself (overflow, ranges,
    /// shift counts) when `dst`'s register type is all the check
    /// establishes, so the replacement needs no check of its own.
    SignalTypeError {
        /// Reg receiving the replacement.
        dst: Reg,
        /// The rejected values: one value, or an operation's operands.
        values: Vec<Reg>,
        /// The `<type-error>` to signal.
        type_error: Box<TypeErrorSite>,
        /// Where execution continues with the replacement.
        resume: LabelId,
        /// Source span.
        span: Span,
    },
    /// Pushes a dynamic condition handler binding for `class` and writes its
    /// token. Selecting the handler raises [`ControlTag::Restart`] with that
    /// token.
    PushHandler {
        /// Destination `u64` token register.
        dst: Reg,
        /// Index into [`Module::restarts`].
        descriptor: usize,
        /// Guard closure register, run on the signalling stack during search.
        guard: Option<Reg>,
        /// Source span.
        span: Span,
    },
    /// Pops the innermost dynamic binding, which must be `token`.
    PopBinding {
        /// Token register returned by the matching push.
        token: Reg,
        /// Source span.
        span: Span,
    },
    /// Runtime host call that may refuse its arguments, such as a vector
    /// index outside the vector: the call raises the check-failed tag and
    /// execution continues at `failed` with `dst` unset. Otherwise it is a
    /// [`Self::RuntimeCall`].
    CheckedRuntimeCall {
        /// Destination register.
        dst: Reg,
        /// Runtime operation.
        op: RuntimeOp,
        /// Argument registers.
        args: Vec<Reg>,
        /// Where execution continues when the call refuses its arguments.
        failed: LabelId,
        /// Source span.
        span: Span,
    },
    /// Unboxes the runtime object a boxed `<object>` holds into `dst`, or,
    /// when it holds a scalar, continues at `otherwise` with `dst` unset.
    UnboxObject {
        /// Destination object register.
        dst: Reg,
        /// Boxed `<object>` register.
        value: Reg,
        /// Where execution continues when the value is not a runtime
        /// object.
        otherwise: LabelId,
        /// Source span.
        span: Span,
    },
    /// Makes the `<no-applicable-method>` a send to `generic` signals when
    /// no method accepts `arguments`: a generic's dispatcher, after its last
    /// method failed to match.
    NoApplicableMethod {
        /// Destination condition register.
        dst: Reg,
        /// The generic the send called.
        generic: sem::GenericFunctionId,
        /// The send's arguments, boxed into a `<vector>`.
        arguments: Reg,
        /// Source span.
        span: Span,
    },
    /// Searches live handlers for `condition` on the signalling stack.
    ///
    /// A selected handler's restart is raised at this instruction. The
    /// results are the values a resuming choice (such as a future
    /// `use-value`) supplies; the run fails as unhandled when nothing applies.
    Signal {
        /// Registers receiving resumption values.
        dsts: Vec<Reg>,
        /// Condition object register.
        condition: Reg,
        /// Source span.
        span: Span,
    },
    /// Opens a protected region nested in the innermost open one.
    EnterRegion {
        /// Clauses tried in order before the enclosing region's.
        catches: Vec<Catch>,
    },
    /// Closes the innermost open protected region.
    LeaveRegion,
    /// Catch target reached only through a protected region clause.
    CatchTarget {
        /// Target label.
        label: LabelId,
        /// Registers receiving the tag payload and the exception reference.
        params: Vec<Reg>,
    },
    /// Pushes a block exit point binding and writes its token.
    PushExit {
        /// Destination `u64` token register.
        dst: Reg,
        /// Source span.
        span: Span,
    },
    /// Fails the run as an expired exit unless the exit point `token` is live.
    CheckExit {
        /// Exit point token register.
        token: Reg,
        /// Source span.
        span: Span,
    },
    /// Raises a control tag with a payload.
    Throw {
        /// Raised tag.
        tag: ControlTag,
        /// Payload registers in tag order.
        payload: Vec<Reg>,
        /// Source span.
        span: Span,
    },
    /// Rethrows a caught exception with its original tag, payload and origin.
    Rethrow {
        /// Exception reference register.
        exception: Reg,
        /// Source span.
        span: Span,
    },
}

/// Lowering error.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LowerError {
    /// Earlier compiler diagnostics prevented lowering.
    Diagnostics {
        /// Diagnostics that must be reported to the caller.
        diagnostics: Vec<Diagnostic>,
    },
    /// Semantic IR broke an invariant lowering relies on. Semantic analysis
    /// accepted the program, so this is an internal compiler error.
    InvalidSemantic {
        /// Error details.
        message: String,
        /// Span of the definition being lowered, when known.
        span: Option<Span>,
    },
}

impl LowerError {
    /// Stable error code for this lowering failure.
    #[must_use]
    pub const fn code(&self) -> DiagnosticCode {
        match self {
            Self::Diagnostics { .. } => DiagnosticCode::LowerBlockedByDiagnostics,
            Self::InvalidSemantic { .. } => DiagnosticCode::LowerInvalidSemantic,
        }
    }

    /// Returns the internal-compiler-error diagnostic that reports this
    /// failure, or `None` when lowering stopped for diagnostics that were
    /// already reported.
    #[must_use]
    pub fn diagnostic(&self) -> Option<Diagnostic> {
        match self {
            Self::Diagnostics { .. } => None,
            Self::InvalidSemantic { message, span } => Some(
                Diagnostic::error(span.unwrap_or_default(), self.code())
                    .with_arg(DiagnosticArg::text("detail", message.clone())),
            ),
        }
    }

    /// Attributes an internal failure to the definition at `definition`,
    /// unless it already names a span.
    fn within(mut self, definition: Span) -> Self {
        if let Self::InvalidSemantic {
            span: span @ None, ..
        } = &mut self
        {
            *span = Some(definition);
        }
        self
    }
}

/// Lowers semantic IR to executable backend-neutral IR.
///
/// `typing` is the soft typing pass's result for `module`. Under
/// [`CodegenPolicy::Off`] it is not read, and the result is what lowering
/// emits without typing; under [`CodegenPolicy::Proved`], checks it proved
/// are dropped or specialized and recorded in [`Module::check_codegen`].
pub fn lower(
    module: &sem::Module,
    typing: &crate::typing::TypingArtifact,
    policy: CodegenPolicy,
) -> Result<Module, LowerError> {
    if !module.diagnostics.is_empty() {
        return Err(LowerError::Diagnostics {
            diagnostics: module.diagnostics.clone(),
        });
    }

    let facts = TypingFacts::new(typing, policy);
    Lowering::new(module, &facts)?.lower_module()
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct LowerIds {
    functions: Vec<FunctionId>,
    function_sigs: Vec<CallableSigId>,
    function_closure_thunks: Vec<Option<FunctionId>>,
    methods: Vec<FunctionId>,
    generics: Vec<FunctionId>,
    generic_sigs: Vec<CallableSigId>,
    generic_closure_thunks: Vec<Option<FunctionId>>,
    closures: Vec<FunctionId>,
    closure_sigs: Vec<CallableSigId>,
    exit_thunks: Vec<ExitThunk>,
    /// The boxed entry of each function's callable values, parallel to
    /// `function_closure_thunks`.
    function_boxed_thunks: Vec<Option<FunctionId>>,
    /// The boxed entry of each generic's callable values, parallel to
    /// `generic_closure_thunks`.
    generic_boxed_thunks: Vec<Option<FunctionId>>,
    /// The boxed entry of each closure, parallel to `closures`; a restart
    /// guard, which is never a callable value, has none.
    closure_boxed: Vec<Option<FunctionId>>,
    /// The keyword entry of each function's callable values that take
    /// keywords, parallel to `function_closure_thunks`: what such a value
    /// holds in its typed entry's place ([`callable::KEYWORD_SHAPE`]).
    function_keyword_entries: Vec<Option<FunctionId>>,
    /// The keyword entry of each generic's callable values that take
    /// keywords, parallel to `generic_closure_thunks`.
    generic_keyword_entries: Vec<Option<FunctionId>>,
    /// The adapter of each signature an untyped value may enter, in
    /// discovery order.
    adapters: Vec<(CallableSigId, FunctionId)>,
    /// The initializer of each constant that is kept in a cell, in
    /// constant id order; a constant that folds to its value has none.
    constant_initializers: Vec<Option<FunctionId>>,
    /// The function each slot default with code of its own runs, by its
    /// declaring class and direct slot, in class and slot order.
    slot_initializers: Vec<(sem::ClassId, sem::SlotId, FunctionId)>,
    /// The function that opens callable values
    /// ([`FunctionKind::CallableParts`]).
    callable_parts: Option<FunctionId>,
    /// Whether any callable value of the program takes `#rest`, so a call
    /// through an untyped value tests its shape for it ([`callable::REST_SHAPE`]).
    rest_values: bool,
    restarts: Vec<RestartDescriptor>,
    call_sigs: Vec<CallableSignature>,
    /// Runtime method selection of each generic, in generic id order, which
    /// both [`Module::dispatch`] and linked sends follow.
    dispatch: Vec<Option<GenericDispatch>>,
}

/// One exit thunk function, shared by every block exit with its signature.
#[derive(Clone, Debug, Eq, PartialEq)]
struct ExitThunk {
    kinds: Vec<sem::ValueKind>,
    signature: CallableSigId,
    function: FunctionId,
    boxed: FunctionId,
}

/// What a callable value of a function or generic calls,
/// for its typed and boxed entries.
struct KnownCallableThunk {
    id: FunctionId,
    name: String,
    callable: sem::KnownCallable,
    target: FunctionId,
    /// The value's signature.
    sig: CallableSigId,
    call_params: Vec<ValueKind>,
    /// Ranges of `limited(<integer>, ...)` parameters, parallel to
    /// `call_params`, which the thunk checks.
    param_ranges: Vec<Option<IntRange>>,
    /// The definition numbering the thunk's entry checks and, per
    /// parameter, the site of its check; checks without one always stay.
    entry_sites: Option<(DefinitionId, Vec<Option<sem::SiteId>>)>,
    rets: Vec<ValueKind>,
    /// The target's `#key` parameters, its last ones, which `call_params`
    /// takes boxed.
    keywords: Vec<KnownKeyword>,
    /// Whether the target's last parameter is `#rest`, so its boxed entry
    /// takes every argument in one vector ([`callable::REST_SHAPE`]).
    rest: bool,
    span: Span,
}

/// One `#key` parameter of a [`KnownCallableThunk`]'s target.
#[derive(Clone, Debug)]
struct KnownKeyword {
    name: String,
    /// The kind the target takes it at.
    kind: ValueKind,
    range: Option<IntRange>,
    /// The default function, called for `$unsupplied`; without one, the
    /// keyword takes `$unsupplied` itself.
    default: Option<sem::FunctionId>,
}

#[derive(Default)]
struct CallableUses<'module> {
    functions: Vec<sem::FunctionId>,
    generics: Vec<sem::GenericFunctionId>,
    exits: Vec<Vec<sem::ValueKind>>,
    restarts: Vec<RestartDescriptor>,
    /// Classes and locals of the module and of the body being walked, for
    /// naming restart sites.
    classes: &'module [sem::Class],
    locals: &'module [sem::Local],
}

struct Lowering<'module> {
    module: &'module sem::Module,
    ids: LowerIds,
    facts: &'module TypingFacts<'module>,
    /// Owner of each closure's check sites; see [`facts::closure_owners`].
    closure_owners: Vec<Option<DefinitionId>>,
}

impl<'module> Lowering<'module> {
    fn new(
        module: &'module sem::Module,
        facts: &'module TypingFacts<'module>,
    ) -> Result<Self, LowerError> {
        let mut ids = LowerIds::default();
        let callable_uses = collect_known_callable_uses(module);
        let mut next = 0_u32;

        for function in &module.functions {
            ids.functions.push(FunctionId(next));
            let signature = callable_signature_from_sem(
                &mut ids.call_sigs,
                &function.param_kinds,
                &function.param_callable_sigs,
                &function.result_kinds,
                &function.result_callable_sigs,
            )?;
            let mut signature = with_keywords(signature, &keyword_names(&function.keywords));
            signature.rest = function.rest;
            let sig = intern_callable_signature(&mut ids.call_sigs, signature);
            ids.function_sigs.push(sig);
            next = next.saturating_add(1);
        }
        for _ in &module.methods {
            ids.methods.push(FunctionId(next));
            next = next.saturating_add(1);
        }
        for generic in &module.generics {
            ids.generics.push(FunctionId(next));
            let signature = generic_callable_signature(module, generic)?;
            let sig = intern_callable_signature(&mut ids.call_sigs, signature);
            ids.generic_sigs.push(sig);
            next = next.saturating_add(1);
        }
        // Thunks are emitted in function and generic id order, so their ids
        // are assigned in that order too, not in order of first use.
        let mut used_functions = callable_uses.functions;
        used_functions.sort_unstable_by_key(|function| function.0);
        let mut used_generics = callable_uses.generics;
        used_generics.sort_unstable_by_key(|generic| generic.0);
        ids.function_closure_thunks
            .resize(module.functions.len(), None);
        for function in used_functions {
            let slot = ids
                .function_closure_thunks
                .get_mut(function.0 as usize)
                .ok_or_else(|| invalid_semantic("function closure thunk id is out of range"))?;
            if slot.is_none() {
                *slot = Some(FunctionId(next));
                next = next.saturating_add(1);
            }
        }
        ids.generic_closure_thunks
            .resize(module.generics.len(), None);
        for generic in used_generics {
            let slot = ids
                .generic_closure_thunks
                .get_mut(generic.0 as usize)
                .ok_or_else(|| invalid_semantic("generic closure thunk id is out of range"))?;
            if slot.is_none() {
                *slot = Some(FunctionId(next));
                next = next.saturating_add(1);
            }
        }
        for closure in &module.closures {
            ids.closures.push(FunctionId(next));
            let signature = callable_signature_from_sem(
                &mut ids.call_sigs,
                &closure.param_kinds,
                &closure.param_callable_sigs,
                &closure.result_kinds,
                &closure.result_callable_sigs,
            )?;
            let signature = CallableSignature {
                rest: closure.rest,
                ..signature
            };
            let sig = intern_callable_signature(&mut ids.call_sigs, signature);
            ids.closure_sigs.push(sig);
            next = next.saturating_add(1);
        }
        for kinds in callable_uses.exits {
            let none = vec![None; kinds.len()];
            let signature =
                callable_signature_from_sem(&mut ids.call_sigs, &kinds, &none, &kinds, &none)?;
            let signature = intern_callable_signature(&mut ids.call_sigs, signature);
            ids.exit_thunks.push(ExitThunk {
                kinds,
                signature,
                function: FunctionId(next),
                boxed: FunctionId(u32::MAX),
            });
            next = next.saturating_add(1);
        }

        intern_recorded_signatures(&mut ids.call_sigs, module)?;
        // Every callable value has a boxed entry too, in the same order.
        let mut take = || {
            let id = FunctionId(next);
            next = next.saturating_add(1);
            id
        };
        ids.function_boxed_thunks = ids
            .function_closure_thunks
            .iter()
            .map(|thunk| thunk.map(|_| take()))
            .collect();
        ids.generic_boxed_thunks = ids
            .generic_closure_thunks
            .iter()
            .map(|thunk| thunk.map(|_| take()))
            .collect();
        ids.closure_boxed = module
            .closures
            .iter()
            .map(|closure| (!closure.restart_guard).then(&mut take))
            .collect();
        for thunk in &mut ids.exit_thunks {
            thunk.boxed = take();
        }
        // A value that takes keywords has a keyword entry too.
        ids.function_keyword_entries = module
            .functions
            .iter()
            .zip(&ids.function_closure_thunks)
            .map(|(function, thunk)| {
                (thunk.is_some() && !function.keywords.is_empty()).then(&mut take)
            })
            .collect();
        ids.generic_keyword_entries = module
            .generics
            .iter()
            .zip(&ids.generic_closure_thunks)
            .map(|(generic, thunk)| {
                (thunk.is_some() && !generic.keywords.is_empty()).then(&mut take)
            })
            .collect();
        // A send that finds no method takes its `use-value` results from
        // the boxed `<object>`s a chooser supplies, adapting each typed
        // callable among them.
        let mut generic_result_sigs = Vec::new();
        for generic in &module.generics {
            for sig in generic.result_callable_sigs.iter().flatten() {
                let signature = callable_signature_from_sem(
                    &mut ids.call_sigs,
                    &sig.params,
                    &sig.param_sigs,
                    &sig.results,
                    &sig.result_sigs,
                )?;
                generic_result_sigs.push(intern_callable_signature(&mut ids.call_sigs, signature));
            }
        }
        // A boxed entry adapts each typed callable it is passed, and an
        // adapter each typed callable it returns.
        let mut pending = Vec::new();
        let mut boxed_params = |sig: CallableSigId| {
            if let Some(signature) = ids.call_sigs.get(sig.0 as usize) {
                pending.extend(signature.params.iter().filter_map(typed_callable));
                // A typed entry adapts each typed callable keyword too.
                pending.extend(
                    signature
                        .keywords
                        .iter()
                        .filter_map(|keyword| typed_callable(&keyword.kind)),
                );
            }
        };
        for (thunk, sig) in ids.function_closure_thunks.iter().zip(&ids.function_sigs) {
            if thunk.is_some() {
                boxed_params(*sig);
            }
        }
        for (thunk, sig) in ids.generic_closure_thunks.iter().zip(&ids.generic_sigs) {
            if thunk.is_some() {
                boxed_params(*sig);
            }
        }
        for (boxed, sig) in ids.closure_boxed.iter().zip(&ids.closure_sigs) {
            if boxed.is_some() {
                boxed_params(*sig);
            }
        }
        pending.extend(generic_result_sigs);
        while let Some(sig) = pending.pop() {
            if ids.adapters.iter().any(|(adapted, _)| *adapted == sig) {
                continue;
            }
            ids.adapters.push((sig, take()));
            if let Some(signature) = ids.call_sigs.get(sig.0 as usize) {
                pending.extend(signature.rets.iter().filter_map(typed_callable));
            }
        }
        ids.constant_initializers = folding_constants(module)
            .into_iter()
            .map(|folds| (!folds).then(&mut take))
            .collect();
        for class in &module.classes {
            for slot in &class.direct_slots {
                if slot.initializer.is_some() {
                    ids.slot_initializers.push((class.id, slot.id, take()));
                }
            }
        }
        // The last id, so a module that never opens a callable value whose
        // shape the tape cannot see leaves it out without renumbering.
        ids.callable_parts = Some(take());
        ids.restarts = callable_uses.restarts;
        ids.rest_values = module
            .functions
            .iter()
            .zip(&ids.function_closure_thunks)
            .any(|(function, thunk)| function.rest && thunk.is_some())
            || module
                .closures
                .iter()
                .any(|closure| closure.rest && !closure.restart_guard);

        let mut this = Self {
            module,
            ids,
            facts,
            // Closure sites are named by their owner under either policy.
            closure_owners: facts::closure_owners(module),
        };
        this.ids.dispatch = module
            .generics
            .iter()
            .map(|generic| this.dispatch_plan(generic))
            .collect::<Result<Vec<_>, LowerError>>()?;
        Ok(this)
    }

    fn lower_module(&self) -> Result<Module, LowerError> {
        let mut functions = Vec::with_capacity(
            self.module.functions.len()
                + self.module.methods.len()
                + self.module.generics.len()
                + self
                    .ids
                    .function_closure_thunks
                    .iter()
                    .filter(|id| id.is_some())
                    .count()
                + self
                    .ids
                    .generic_closure_thunks
                    .iter()
                    .filter(|id| id.is_some())
                    .count()
                + self.module.closures.len(),
        );
        let mut main = None;
        let mut checks = Vec::new();

        for function in &self.module.functions {
            if function.name == "main" {
                main = Some(self.lower_function_id(function.id)?);
            }
            functions.push(
                self.lower_function(function, &mut checks)
                    .map_err(|error| error.within(function.span))?,
            );
        }
        for method in &self.module.methods {
            functions.push(
                self.lower_method(method, &mut checks)
                    .map_err(|error| error.within(method.span))?,
            );
        }
        for generic in &self.module.generics {
            functions.push(
                self.lower_dispatcher(generic)
                    .map_err(|error| error.within(generic.span))?,
            );
        }
        for function in &self.module.functions {
            if self
                .ids
                .function_closure_thunks
                .get(function.id.0 as usize)
                .and_then(|id| *id)
                .is_some()
            {
                functions.push(self.lower_function_closure_thunk(function, &mut checks)?);
            }
        }
        for generic in &self.module.generics {
            if self
                .ids
                .generic_closure_thunks
                .get(generic.id.0 as usize)
                .and_then(|id| *id)
                .is_some()
            {
                functions.push(self.lower_generic_closure_thunk(generic)?);
            }
        }
        for closure in &self.module.closures {
            functions.push(
                self.lower_closure(closure, &mut checks)
                    .map_err(|error| error.within(closure.span))?,
            );
        }
        for thunk in &self.ids.exit_thunks {
            functions.push(self.lower_exit_thunk(thunk)?);
        }
        for function in &self.module.functions {
            if let Some(Some(boxed)) = self.ids.function_boxed_thunks.get(function.id.0 as usize) {
                functions.push(self.lower_function_boxed_thunk(function, *boxed)?);
            }
        }
        for generic in &self.module.generics {
            if let Some(Some(boxed)) = self.ids.generic_boxed_thunks.get(generic.id.0 as usize) {
                functions.push(self.lower_generic_boxed_thunk(generic, *boxed)?);
            }
        }
        for closure in &self.module.closures {
            if let Some(Some(boxed)) = self.ids.closure_boxed.get(closure.id.0 as usize) {
                functions.push(
                    self.lower_closure_boxed(closure, *boxed)
                        .map_err(|error| error.within(closure.span))?,
                );
            }
        }
        for thunk in &self.ids.exit_thunks {
            functions.push(self.lower_exit_boxed_thunk(thunk)?);
        }
        for function in &self.module.functions {
            if let Some(Some(entry)) = self
                .ids
                .function_keyword_entries
                .get(function.id.0 as usize)
            {
                let spec = self.function_thunk(function)?;
                functions.push(self.lower_known_callable_boxed_thunk(&spec, *entry, true)?);
            }
        }
        for generic in &self.module.generics {
            if let Some(Some(entry)) = self.ids.generic_keyword_entries.get(generic.id.0 as usize) {
                let spec = self.generic_thunk(generic)?;
                functions.push(self.lower_known_callable_boxed_thunk(&spec, *entry, true)?);
            }
        }
        for (signature, id) in &self.ids.adapters {
            functions.push(self.lower_adapter(*signature, *id)?);
        }
        for (constant, id) in self
            .module
            .constants
            .iter()
            .zip(&self.ids.constant_initializers)
        {
            if let Some(id) = id {
                functions.push(
                    self.lower_constant_initializer(constant, *id, &mut checks)
                        .map_err(|error| error.within(constant.span))?,
                );
            }
        }
        for (class, slot, id) in &self.ids.slot_initializers {
            let class = self
                .module
                .classes
                .get(class.0 as usize)
                .ok_or_else(|| invalid_semantic("slot default class is out of range"))?;
            let slot = class
                .direct_slots
                .get(slot.0 as usize)
                .ok_or_else(|| invalid_semantic("slot default slot is out of range"))?;
            let initializer = slot
                .initializer
                .as_ref()
                .ok_or_else(|| invalid_semantic("slot default has no initializer"))?;
            functions.push(
                self.lower_slot_initializer(class, slot, initializer, *id, &mut checks)
                    .map_err(|error| error.within(slot.span))?,
            );
        }
        if let Some(parts) = self.ids.callable_parts
            && functions.iter().any(|function| {
                function
                    .instructions
                    .iter()
                    .any(|instr| matches!(instr, Instr::Call { callee, .. } if *callee == parts))
            })
        {
            functions.push(self.lower_callable_parts());
        }

        let host_functions = self
            .module
            .host_functions
            .iter()
            .map(|function| {
                Ok(HostFunction {
                    id: function.id,
                    name: function.name.clone(),
                    params: self.value_kinds(&function.param_kinds)?,
                    ret: self.value_kind(function.result_kind)?,
                })
            })
            .collect::<Result<Vec<_>, LowerError>>()?;

        let stack_overflow = self
            .module
            .condition_class(sem::ConditionClass::StackOverflowError)
            .ok_or_else(|| invalid_semantic("the <stack-overflow-error> class is missing"))?;
        for function in &mut functions {
            peephole::optimize(function);
            // After the peephole pass, which drops the unreachable blocks
            // that would otherwise hide where a region's code ends.
            catch_stack_overflow(function, stack_overflow);
        }
        let dispatch = self.ids.dispatch.clone();
        let check_codegen = merge_check_records(checks);
        Ok(Module {
            runtime: runtime_bridge::runtime_layout_from_sem(self.module),
            restarts: self.ids.restarts.clone(),
            call_sigs: self.ids.call_sigs.clone(),
            host_functions,
            functions,
            main,
            dispatch,
            contracts: contracts(self.module),
            assumptions: self.facts.closed_world(self.module, &check_codegen),
            check_codegen,
        })
    }

    /// How the runtime can select `generic`'s method without its dispatcher.
    ///
    /// Selection needs the class of every specialized argument, so a generic
    /// that dispatches on an unboxed scalar parameter, which the dispatcher
    /// decides statically, has no plan. A method is called directly only
    /// when the dispatcher would pass its arguments and results through
    /// unchanged; otherwise the send falls back to the dispatcher.
    fn dispatch_plan(
        &self,
        generic: &sem::GenericFunction,
    ) -> Result<Option<GenericDispatch>, LowerError> {
        let generic_rets = self.value_kinds(&generic.result_kinds)?;
        let mut cases = Vec::new();
        let mut positions = Vec::new();
        for method in sorted_methods(self.module, generic) {
            if method.specializers.len() != generic.arity || method.params.len() != generic.arity {
                return Ok(None);
            }
            let mut specializers = Vec::with_capacity(generic.arity);
            let mut direct = self.value_kinds(&method.result_kinds)? == generic_rets;
            for (index, specializer) in method.specializers.iter().copied().enumerate() {
                let dispatched = dispatcher_param_kind(self.module, generic, index);
                let specializer = specializer.filter(|class| *class != sem::OBJECT_CLASS_ID);
                if specializer.is_some() {
                    if !matches!(dispatched, ValueKind::Object(_) | ValueKind::Any) {
                        return Ok(None);
                    }
                    if !positions.contains(&index) {
                        positions.push(index);
                    }
                }
                let local = method
                    .locals
                    .get(method.params[index].0 as usize)
                    .ok_or_else(|| invalid_semantic("method parameter local id is out of range"))?;
                let param = self.value_kind(local.kind)?;
                let passes_through = param == dispatched
                    || (matches!(dispatched, ValueKind::Object(_))
                        && specializer
                            .is_some_and(|class| param == ValueKind::Object(Some(class))));
                direct &= passes_through;
                specializers.push(specializer);
            }
            cases.push(DispatchCase {
                method: method.id,
                specializers,
                direct,
            });
        }
        positions.sort_unstable();
        Ok(Some(GenericDispatch { cases, positions }))
    }

    fn lower_function(
        &self,
        function: &sem::Function,
        checks: &mut Vec<CheckCodegenRecord>,
    ) -> Result<Function, LowerError> {
        let mut body = BodyLowering::for_function(self.module, &self.ids, function)?
            .typed(self.facts, Some(function.definition));
        // A function used as a value may be entered through it, by callers
        // that check none of its union parameters.
        body.check_union_entry(&function.entry_checks, function.span)?;
        body.home_params(&function.params, function.span)?;
        let rets = self.value_kinds(&function.result_kinds)?;
        let ret = rets.first().copied().unwrap_or(ValueKind::Any);
        body.lower_retryable_block(&function.body, &rets, function.span)?;
        checks.append(&mut body.checks);
        Ok(Function {
            id: self.lower_function_id(function.id)?,
            name: function.name.clone(),
            kind: FunctionKind::Function(function.id),
            register_kinds: body.register_kinds,
            params: body.params,
            ret,
            rets,
            locals: body.locals,
            instructions: body.instructions,
            span: function.span,
        })
    }

    /// Lowers a constant's initializer as a function of its own, with the
    /// initializer's locals as its frame and its checks the constant's.
    fn lower_constant_initializer(
        &self,
        constant: &sem::Constant,
        id: FunctionId,
        checks: &mut Vec<CheckCodegenRecord>,
    ) -> Result<Function, LowerError> {
        let mut body = BodyLowering::new(self.module, &self.ids, &constant.locals)
            .typed(self.facts, Some(constant.definition));
        let ret = body.value_kind_with_callable_signature(
            constant.result_kind,
            constant.callable_signature.as_ref(),
        )?;
        let block = sem::Block {
            statements: Vec::new(),
            result: constant.value.clone(),
            span: constant.span,
        };
        body.lower_block(&block, &[ret])?;
        checks.append(&mut body.checks);
        Ok(Function {
            id,
            name: format!("{}#initializer", constant.name),
            kind: FunctionKind::ConstantInitializer(constant.id),
            register_kinds: body.register_kinds,
            params: body.params,
            ret,
            rets: vec![ret],
            locals: body.locals,
            instructions: body.instructions,
            span: constant.span,
        })
    }

    /// Lowers a slot default's code as a function of its own, with the
    /// default's locals as its frame and its checks the slot's.
    fn lower_slot_initializer(
        &self,
        class: &sem::Class,
        slot: &sem::Slot,
        initializer: &sem::SlotInitializer,
        id: FunctionId,
        checks: &mut Vec<CheckCodegenRecord>,
    ) -> Result<Function, LowerError> {
        let mut body = BodyLowering::new(self.module, &self.ids, &initializer.locals)
            .typed(self.facts, Some(slot.definition));
        let ret =
            body.value_kind_with_callable_signature(slot.kind, slot.callable_signature.as_ref())?;
        let block = sem::Block {
            statements: Vec::new(),
            result: initializer.value.clone(),
            span: initializer.value.span(),
        };
        body.lower_block(&block, &[ret])?;
        checks.append(&mut body.checks);
        Ok(Function {
            id,
            name: format!("{}.{}#default", class.name, slot.name),
            kind: FunctionKind::SlotDefault {
                class: class.id,
                slot: slot.id,
            },
            register_kinds: body.register_kinds,
            params: body.params,
            ret,
            rets: vec![ret],
            locals: body.locals,
            instructions: body.instructions,
            span: slot.span,
        })
    }

    fn lower_method(
        &self,
        method: &sem::Method,
        checks: &mut Vec<CheckCodegenRecord>,
    ) -> Result<Function, LowerError> {
        let mut body = BodyLowering::for_method(self.module, &self.ids, method)?
            .typed(self.facts, Some(method.definition));
        body.home_params(&method.params, method.span)?;
        let rets = self.value_kinds(&method.result_kinds)?;
        let ret = rets.first().copied().unwrap_or(ValueKind::Any);
        body.lower_retryable_block(&method.body, &rets, method.span)?;
        checks.append(&mut body.checks);
        let generic = self
            .module
            .generics
            .get(method.generic.0 as usize)
            .ok_or_else(|| invalid_semantic("generic id is out of range"))?;
        Ok(Function {
            id: self.lower_method_id(method.id)?,
            name: format!("{}#method{}", generic.name, method.id.0),
            kind: FunctionKind::Method(method.id),
            register_kinds: body.register_kinds,
            params: body.params,
            ret,
            rets,
            locals: body.locals,
            instructions: body.instructions,
            span: method.span,
        })
    }

    fn lower_dispatcher(&self, generic: &sem::GenericFunction) -> Result<Function, LowerError> {
        if generic.dispatch_param >= generic.arity {
            return Err(invalid_semantic(
                "generic dispatch parameter is out of range",
            ));
        }

        let mut body = BodyLowering::for_dispatcher(self.module, &self.ids, generic);
        // Typing classifies none of a dispatcher's checks; they are named
        // by the generic and their span.
        body.site_owner = Some(generic.definition);
        let rets = self.value_kinds(&generic.result_kinds)?;
        let ret = rets.first().copied().unwrap_or(ValueKind::Any);
        body.lower_dispatcher(generic)?;
        Ok(Function {
            id: self.lower_generic_id(generic.id)?,
            name: format!("{}#dispatch", generic.name),
            kind: FunctionKind::Dispatcher(generic.id),
            register_kinds: body.register_kinds,
            params: body.params,
            ret,
            rets,
            locals: body.locals,
            instructions: body.instructions,
            span: generic.span,
        })
    }

    fn lower_function_id(&self, id: sem::FunctionId) -> Result<FunctionId, LowerError> {
        self.ids
            .functions
            .get(id.0 as usize)
            .copied()
            .ok_or_else(|| invalid_semantic("function id is out of range"))
    }

    fn lower_method_id(&self, id: sem::MethodId) -> Result<FunctionId, LowerError> {
        self.ids
            .methods
            .get(id.0 as usize)
            .copied()
            .ok_or_else(|| invalid_semantic("method id is out of range"))
    }

    fn lower_generic_id(&self, id: sem::GenericFunctionId) -> Result<FunctionId, LowerError> {
        self.ids
            .generics
            .get(id.0 as usize)
            .copied()
            .ok_or_else(|| invalid_semantic("generic id is out of range"))
    }

    fn lower_closure_id(&self, id: sem::ClosureId) -> Result<FunctionId, LowerError> {
        self.ids
            .closures
            .get(id.0 as usize)
            .copied()
            .ok_or_else(|| invalid_semantic("closure id is out of range"))
    }

    fn value_kind(&self, kind: sem::ValueKind) -> Result<ValueKind, LowerError> {
        match kind {
            sem::ValueKind::KnownCallable(callable) => Ok(ValueKind::Closure(Some(
                known_callable_sig(&self.ids, callable)?,
            ))),
            _ => value_kind(kind),
        }
    }

    fn value_kinds(&self, kinds: &[sem::ValueKind]) -> Result<Vec<ValueKind>, LowerError> {
        kinds
            .iter()
            .copied()
            .map(|kind| self.value_kind(kind))
            .collect()
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct Value {
    reg: Reg,
    kind: ValueKind,
    reachable: bool,
}

/// An exit point pushed by a `block` in the current body.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct BoundExit {
    token: Value,
    signature: CallableSigId,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct MatchScratch {
    class_const: Reg,
    cond: Reg,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct MatchLabels {
    success: LabelId,
    failure: LabelId,
}

struct BodyLowering<'module> {
    module: &'module sem::Module,
    ids: &'module LowerIds,
    source_locals: &'module [sem::Local],
    captures: &'module [sem::Capture],
    env: Option<Value>,
    params: Vec<Param>,
    locals: Vec<Local>,
    instructions: Vec<Instr>,
    local_regs: Vec<Option<Value>>,
    active_constants: Vec<sem::ConstantId>,
    register_kinds: Vec<ValueKind>,
    next_reg: Reg,
    next_label: u32,
    /// Typing facts lowering may act on, or `None` for generated code with
    /// no check sites of its own.
    facts: Option<&'module TypingFacts<'module>>,
    /// Definition whose typing decides the sites being lowered: the body's
    /// own definition, or a constant's while its value is lowered inline.
    owner: Option<DefinitionId>,
    /// Definition whose sites the checks being lowered are, which names
    /// them in the `<type-error>`s they signal: [`Self::owner`], except in
    /// a numeric method's body inlined at a send, whose sites are the
    /// method's although its typing does not apply there.
    site_owner: Option<DefinitionId>,
    /// Sites a typing fact changed, in lowering order.
    checks: Vec<CheckCodegenRecord>,
    /// The closure whose body this is, which names its locals' and
    /// captures' typing bindings.
    closure: Option<sem::ClosureId>,
    /// Scalars unboxed from a boxed local an `instance?` test refined, with
    /// the boxed register they came from, innermost last. Boxing one of them
    /// again reuses the box it came from.
    unboxed_locals: Vec<(Reg, Reg)>,
    /// The exit procedures of the blocks whose bodies are being lowered,
    /// innermost last, by the local each is bound to: a call of one is
    /// lowered as the exit it makes ([`Self::lower_exit_call`]).
    exits: Vec<(sem::LocalId, BoundExit)>,
    /// Callable value registers the tape knows the shape of: parameters,
    /// results of calls, captures and new callable values, each written
    /// once, whose contract says so ([`Self::open_callable`]).
    proven_callables: Vec<Reg>,
    /// Join registers of callable values, with whether every value moved
    /// into them so far is one whose shape the tape knows: the tape keeps a
    /// fact every incoming path agrees on.
    callable_joins: Vec<(Reg, bool)>,
    /// Reads of assigned locals in the body being lowered that may use the
    /// local's register without copying it; see [`reads`].
    direct_reads: Vec<*const sem::Expr>,
}

impl<'module> BodyLowering<'module> {
    fn new(
        module: &'module sem::Module,
        ids: &'module LowerIds,
        source_locals: &'module [sem::Local],
    ) -> Self {
        Self {
            module,
            ids,
            source_locals,
            captures: &[],
            env: None,
            params: Vec::new(),
            locals: Vec::new(),
            instructions: Vec::new(),
            local_regs: vec![None; source_locals.len()],
            active_constants: Vec::new(),
            register_kinds: Vec::new(),
            next_reg: register_at(0),
            next_label: 0,
            facts: None,
            owner: None,
            site_owner: None,
            checks: Vec::new(),
            closure: None,
            unboxed_locals: Vec::new(),
            exits: Vec::new(),
            proven_callables: Vec::new(),
            callable_joins: Vec::new(),
            direct_reads: Vec::new(),
        }
    }

    /// The `<type-error>` a failing check of `kind` signals: at `site` of
    /// the current site owner, or, for a check typing does not classify, at
    /// `span` in it.
    fn type_error(
        &self,
        kind: TypeErrorKind,
        expected: TypeObject,
        site: Option<sem::SiteId>,
        span: Span,
    ) -> Box<TypeErrorSite> {
        type_error_site(
            kind,
            expected,
            check_site_name(self.site_owner, site, span),
            span,
        )
    }

    /// The typing decision for `site` in the current owner, if lowering may
    /// act on one.
    fn fact(&self, site: sem::SiteId) -> Option<&'module typing::TypingDecision> {
        self.facts?.decision(self.owner, site)
    }

    /// Whether typing proved the check at `site` passes, or that no value
    /// reaches it.
    fn proved(&self, site: sem::SiteId) -> bool {
        self.fact(site)
            .is_some_and(|decision| decision.verdict == typing::TypingVerdict::Proved)
    }

    /// The outcome typing proved for the `instance?` test at `site`, if any.
    ///
    /// A test no value reaches is left alone: either outcome would do, and
    /// dropping a branch on it gains nothing.
    fn decided_test(&self, site: sem::SiteId) -> Option<bool> {
        let decision = self.fact(site)?;
        if decision.rule == typing::TypingRule::Unreachable {
            return None;
        }
        match decision.verdict {
            typing::TypingVerdict::Proved => Some(true),
            typing::TypingVerdict::Refuted => Some(false),
            typing::TypingVerdict::Checked => None,
        }
    }

    /// The constant a decided `instance?` test at `site` becomes; its
    /// operand has already been evaluated for effect.
    fn decided_test_value(&mut self, site: sem::SiteId, outcome: bool, span: Span) -> Value {
        self.record(site, CheckCodegen::Elided);
        let result = self.alloc(ValueKind::Bool);
        self.instructions.push(Instr::ConstBool {
            dst: result.reg,
            value: outcome,
            span,
        });
        result
    }

    /// A read of a local or capture whose use gives it a narrower class
    /// than its register's, such as after an `instance?` test: the value
    /// at that class with no cast, when flow typing established the class
    /// itself. The fact describes the value read, which the register holds
    /// until the read is used: a shared local's read is a fresh copy of its
    /// cell, other captures are immutable, and an assignment that could
    /// change an assigned local's register first is read from a copy
    /// ([`reads`]).
    fn proved_read(
        &self,
        value: Value,
        expected: ValueKind,
        binding: typing::Binding,
        span: Span,
    ) -> Option<Value> {
        let ValueKind::Object(Some(class)) = expected else {
            return None;
        };
        if value.kind == expected || !matches!(value.kind, ValueKind::Object(_)) {
            return None;
        }
        let ty = self.facts?.read_type(self.owner, binding, span)?;
        let cone = interloko_model::types::Type::of(
            interloko_model::types::Atom::Cone(class),
            self.module,
        );
        ty.is_subtype(&cone, self.module).then_some(Value {
            kind: expected,
            ..value
        })
    }

    /// Records that a typing fact changed what `site` of the current owner
    /// emits.
    fn record(&mut self, site: sem::SiteId, codegen: CheckCodegen) {
        if let Some(owner) = self.owner {
            self.checks.push(CheckCodegenRecord {
                owner,
                site,
                codegen,
            });
        }
    }

    fn value_kind(&self, kind: sem::ValueKind) -> Result<ValueKind, LowerError> {
        match kind {
            sem::ValueKind::KnownCallable(callable) => Ok(ValueKind::Closure(Some(
                known_callable_sig(self.ids, callable)?,
            ))),
            _ => value_kind(kind),
        }
    }

    fn value_kind_with_callable_signature(
        &self,
        kind: sem::ValueKind,
        callable_signature: Option<&sem::CallableSignature>,
    ) -> Result<ValueKind, LowerError> {
        if let Some(signature) = callable_signature {
            let sig = sem_callable_signature_id(self.ids, signature)?;
            return Ok(ValueKind::Closure(Some(sig)));
        }
        self.value_kind(kind)
    }

    fn value_kinds(&self, kinds: &[sem::ValueKind]) -> Result<Vec<ValueKind>, LowerError> {
        kinds
            .iter()
            .copied()
            .map(|kind| self.value_kind(kind))
            .collect()
    }

    /// Adds a parameter of `kind` named `name` to a function built without a
    /// source body, such as a thunk.
    fn push_param(&mut self, name: &str, kind: ValueKind) -> Value {
        let value = self.alloc(kind);
        if matches!(kind, ValueKind::Closure(_)) {
            self.proven_callables.push(value.reg);
        }
        self.params.push(Param {
            source: None,
            name: name.into(),
            kind,
            reg: value.reg,
        });
        value
    }

    /// This body's registers, labels and instructions, to emit code shared
    /// with functions lowered without a body.
    fn code(&mut self) -> CodeBuffer<'_> {
        CodeBuffer {
            register_kinds: &mut self.register_kinds,
            next_label: &mut self.next_label,
            instructions: &mut self.instructions,
        }
    }

    fn alloc(&mut self, kind: ValueKind) -> Value {
        let value = Value {
            reg: self.next_reg,
            kind,
            reachable: true,
        };
        assert_eq!(register_at(self.register_kinds.len()), self.next_reg);
        self.register_kinds.push(kind);
        self.next_reg = register_at(self.register_kinds.len());
        value
    }

    /// Whether every instance of `class` and its subclasses is a native object: of a class
    /// the program or the kernel's conditions define, never a built-in value, a host-backed
    /// object or a bare `<object>`. Nothing but the same object denotes such an instance.
    fn native_instances(&self, class: sem::ClassId) -> bool {
        class != sem::OBJECT_CLASS_ID
            && self.module.classes.iter().all(|candidate| {
                !self.module.is_same_or_subclass(candidate.id, class)
                    || matches!(
                        candidate.origin,
                        sem::ClassOrigin::Native | sem::ClassOrigin::Condition { .. }
                    )
            })
    }

    /// Whether `==` with an operand of `kind` compares boxed handles alone; see
    /// [`Instr::Identical`].
    fn by_handle(&self, kind: ValueKind) -> bool {
        matches!(kind, ValueKind::Object(Some(class)) if self.native_instances(class))
    }

    fn alloc_label(&mut self) -> LabelId {
        let label = LabelId(self.next_label);
        self.next_label = self.next_label.saturating_add(1);
        label
    }

    fn set_local(&mut self, id: sem::LocalId, value: Value) -> Result<(), LowerError> {
        let Some(slot) = self.local_regs.get_mut(id.0 as usize) else {
            return Err(invalid_semantic("local id is out of range"));
        };
        *slot = Some(value);
        Ok(())
    }

    fn current_local(&self, id: sem::LocalId) -> Option<&sem::Local> {
        self.source_locals.get(id.0 as usize)
    }
}

/// Which constants fold, in constant id order: those whose value is the
/// same wherever it is computed and cheap to compute, so a read computes it
/// in place instead of keeping it in a cell. Numbers, booleans, symbols,
/// metaobjects and known functions fold, and float arithmetic and
/// comparisons over them. Anything that allocates or runs code of its own
/// (a string, a vector, an object, a call, a closure) does not, nor does
/// anything with a check that could fail (integer arithmetic, a range check
/// or a conversion), which runs once in the constant's initializer instead.
/// A constant whose value, with the folding constants it reads expanded,
/// would exceed [`MAX_FOLDED_CONSTANT_SIZE`] nodes is kept in a cell too.
fn folding_constants(module: &sem::Module) -> Vec<bool> {
    /// Each constant's expanded size once known: `Some(None)` when it does
    /// not fold, or is being measured (a cycle never folds).
    fn constant_size(
        module: &sem::Module,
        sizes: &mut Vec<Option<Option<usize>>>,
        index: usize,
    ) -> Option<usize> {
        if let Some(known) = sizes.get(index).copied().flatten() {
            return known;
        }
        let constant = module.constants.get(index)?;
        sizes[index] = Some(None);
        let size = if constant.locals.is_empty() {
            expr_size(module, sizes, &constant.value)
                .filter(|size| *size <= MAX_FOLDED_CONSTANT_SIZE)
        } else {
            None
        };
        sizes[index] = Some(size);
        size
    }
    fn expr_size(
        module: &sem::Module,
        sizes: &mut Vec<Option<Option<usize>>>,
        expr: &sem::Expr,
    ) -> Option<usize> {
        use sem::Expr as E;
        match expr {
            E::ConstI64 { .. }
            | E::ConstF64 { .. }
            | E::Const32 { .. }
            | E::ConstBool { .. }
            | E::SymbolLiteral { .. }
            | E::ClassObject { .. }
            | E::TypeObject { .. }
            | E::GenericFunctionObject { .. }
            | E::KnownCallable { .. } => Some(1),
            E::Negate {
                value, site: None, ..
            } => expr_size(module, sizes, value).map(|size| size + 1),
            E::Binary {
                lhs,
                rhs,
                site: None,
                ..
            }
            | E::Compare { lhs, rhs, .. }
            | E::MixedCompare { lhs, rhs, .. } => {
                let lhs = expr_size(module, sizes, lhs)?;
                let rhs = expr_size(module, sizes, rhs)?;
                Some(lhs + rhs + 1)
            }
            E::ConstantRef { constant, .. } => constant_size(module, sizes, constant.0 as usize),
            _ => None,
        }
    }
    let mut sizes = vec![None; module.constants.len()];
    (0..module.constants.len())
        .map(|index| constant_size(module, &mut sizes, index).is_some())
        .collect()
}

/// The most expression nodes a folding constant expands to where it is
/// read; a larger one is kept in a cell.
const MAX_FOLDED_CONSTANT_SIZE: usize = 32;

fn value_kind(kind: sem::ValueKind) -> Result<ValueKind, LowerError> {
    match kind {
        // A union's values are boxed `<object>`s.
        sem::ValueKind::Any | sem::ValueKind::Union(_) => Ok(ValueKind::Any),
        sem::ValueKind::I64 => Ok(ValueKind::I64),
        sem::ValueKind::F64 => Ok(ValueKind::F64),
        sem::ValueKind::I32 => Ok(ValueKind::I32),
        sem::ValueKind::U32 => Ok(ValueKind::U32),
        sem::ValueKind::F32 => Ok(ValueKind::F32),
        sem::ValueKind::Bool => Ok(ValueKind::Bool),
        sem::ValueKind::Char => Ok(ValueKind::Char),
        sem::ValueKind::Position => Ok(ValueKind::Position),
        sem::ValueKind::String(class)
        | sem::ValueKind::Symbol(class)
        | sem::ValueKind::Vector(class) => Ok(ValueKind::Object(Some(class))),
        sem::ValueKind::Object(class) => Ok(ValueKind::Object(Some(class))),
        sem::ValueKind::ClassObject(class) => Ok(ValueKind::ClassObject(Some(class))),
        sem::ValueKind::GenericFunctionObject(generic) => {
            Ok(ValueKind::GenericFunctionObject(Some(generic)))
        }
        sem::ValueKind::MethodObject(method) => Ok(ValueKind::MethodObject(Some(method))),
        sem::ValueKind::SlotDescriptorObject { .. } => Ok(ValueKind::SlotDescriptorObject),
        sem::ValueKind::Callable => Ok(ValueKind::Closure(None)),
        sem::ValueKind::KnownCallable(sem::KnownCallable::DirectFunction(_))
        | sem::ValueKind::KnownCallable(sem::KnownCallable::GenericFunction(_)) => {
            Ok(ValueKind::Closure(None))
        }
        sem::ValueKind::Error => Err(invalid_semantic("semantic value kind is invalid")),
    }
}

/// The contracts lowering trusts, in the order a code unit records them.
fn contracts(module: &sem::Module) -> Contracts {
    Contracts {
        generics: module
            .generics
            .iter()
            .map(|generic| module.generic_contract(generic))
            .collect(),
        methods: module
            .methods
            .iter()
            .map(|method| module.method_contract(method))
            .collect(),
        functions: module
            .functions
            .iter()
            .map(|function| (function.name.clone(), module.function_contract(function)))
            .collect(),
    }
}

/// The register type a value of `kind` travels in, for the kinds a text
/// operation takes.
const fn value_type_of_kind(kind: ValueKind) -> Option<execution_tape::program::ValueType> {
    use execution_tape::program::ValueType;
    match kind {
        ValueKind::I64 | ValueKind::Position => Some(ValueType::I64),
        ValueKind::Bool => Some(ValueType::Bool),
        ValueKind::Char => Some(ValueType::U32),
        ValueKind::Object(_) => Some(interloko_runtime::object_type()),
        _ => None,
    }
}

fn lowered_runtime_class(module: &sem::Module, kind: ValueKind) -> Option<sem::ClassId> {
    match kind {
        ValueKind::Object(Some(class)) => Some(class),
        ValueKind::ClassObject(_) => builtin_class(module, sem::BuiltinValueClass::Class),
        ValueKind::GenericFunctionObject(_) => {
            builtin_class(module, sem::BuiltinValueClass::GenericFunction)
        }
        ValueKind::MethodObject(_) => builtin_class(module, sem::BuiltinValueClass::Method),
        ValueKind::SlotDescriptorObject => {
            builtin_class(module, sem::BuiltinValueClass::SlotDescriptor)
        }
        ValueKind::Any
        | ValueKind::I64
        | ValueKind::F64
        | ValueKind::I32
        | ValueKind::U32
        | ValueKind::F32
        | ValueKind::U64
        | ValueKind::Bool
        | ValueKind::Char
        | ValueKind::Position
        | ValueKind::Function(_)
        | ValueKind::Closure(_)
        | ValueKind::Entry
        | ValueKind::Aggregate
        | ValueKind::Exn
        | ValueKind::Str
        | ValueKind::Array(_)
        | ValueKind::Object(None) => None,
    }
}

/// The name source gives `definition`: a function's or constant's own, or
/// a method's generic's.
fn definition_source_name(module: &sem::Module, definition: DefinitionId) -> Option<String> {
    if let Some(function) = module
        .functions
        .iter()
        .find(|function| function.definition == definition)
    {
        return Some(function.name.clone());
    }
    if let Some(constant) = module
        .constants
        .iter()
        .find(|constant| constant.definition == definition)
    {
        return Some(constant.name.clone());
    }
    if let Some(method) = module
        .methods
        .iter()
        .find(|method| method.definition == definition)
    {
        return module
            .generics
            .get(method.generic.0 as usize)
            .map(|generic| generic.name.clone());
    }
    module.slot_default_name(definition)
}

fn builtin_class(module: &sem::Module, kind: sem::BuiltinValueClass) -> Option<sem::ClassId> {
    module
        .classes
        .iter()
        .find(|class| class.origin == sem::ClassOrigin::BuiltinValue { kind })
        .map(|class| class.id)
}

/// Builds the `<type-error>` site a failing check signals.
fn type_error_site(
    kind: TypeErrorKind,
    expected: TypeObject,
    site: String,
    span: Span,
) -> Box<TypeErrorSite> {
    Box::new(TypeErrorSite {
        kind,
        expected,
        site,
        span: span.start..span.end,
        indices: false,
    })
}

/// Names where a check is for the `<type-error>` it signals: the EOP id of
/// its typing decision, `typing:<owner>:s<n>`, when typing classifies it,
/// and otherwise `check:<owner>@<start>..<end>`, by its owner and span.
fn check_site_name(owner: Option<DefinitionId>, site: Option<sem::SiteId>, span: Span) -> String {
    match (owner, site) {
        (Some(owner), Some(site)) => format!("typing:{owner}:{site}"),
        (Some(owner), None) => format!("check:{owner}@{}..{}", span.start, span.end),
        (None, _) => format!("check@{}..{}", span.start, span.end),
    }
}

/// The expected type of a check that a value is an instance of `class`.
const fn class_expected(class: sem::ClassId) -> TypeObject {
    TypeObject::Class(class)
}

/// The expected type of a check that a value is a class object naming
/// `bound` or one of its subclasses: Dylan's `subclass(<bound>)`.
const fn class_object_expected(bound: sem::ClassId) -> TypeObject {
    TypeObject::Subclass(bound)
}

/// The expected type of a check whose result has register kind `kind`:
/// `<integer>`, `<i32>`, `<u32>`, a float class, `<boolean>` or
/// `<function>`.
fn kind_expected(module: &sem::Module, kind: ValueKind) -> TypeObject {
    let class = match kind {
        ValueKind::Closure(_) => sem::BuiltinValueClass::Function,
        ValueKind::I32 => return TypeObject::named(sem::LimitedInteger::I32),
        ValueKind::U32 => return TypeObject::named(sem::LimitedInteger::U32),
        ValueKind::F64 => sem::BuiltinValueClass::DoubleFloat,
        ValueKind::F32 => sem::BuiltinValueClass::SingleFloat,
        ValueKind::Bool => sem::BuiltinValueClass::Boolean,
        ValueKind::Char => sem::BuiltinValueClass::Character,
        ValueKind::Position => sem::BuiltinValueClass::StringPosition,
        _ => sem::BuiltinValueClass::Integer,
    };
    module
        .builtin_value_class(class)
        .map_or(TypeObject::Class(sem::OBJECT_CLASS_ID), TypeObject::Class)
}

/// Has every region of `function` catch a stack overflow
/// ([`ControlTag::StackOverflow`]) ahead of any catch-all, and signal
/// `<stack-overflow-error>` from a target inside the region.
///
/// The innermost region around the call that ran out catches it in the
/// frame that made the call, or in the nearest frame below with a region
/// when that frame has none (a dispatcher's or an adapter's, which bind
/// no handlers), so the condition is signalled with every handler, exit
/// and cleanup of that frame still in place, as any other error is: the
/// target is inside the region, whose own clauses still catch what the
/// signal throws, such as a restart of a `handle` in the same frame. The
/// handlers run in the headroom the run keeps above the stack that ran
/// out ([`interloko_runtime::driver::STACK_OVERFLOW_HEADROOM`]). The call
/// cannot go on, so a handler that resumes the condition traps.
///
/// The labels and registers it adds come after the function's own, which
/// keep their numbers, and each target sits at the end of its region, so
/// the code the region protects keeps its place.
fn catch_stack_overflow(function: &mut Function, class: sem::ClassId) {
    let mut next_label = function
        .instructions
        .iter()
        .filter_map(|instr| match instr {
            Instr::Label { label } | Instr::CatchTarget { label, .. } => Some(label.0 + 1),
            _ => None,
        })
        .max()
        .unwrap_or(0);
    let mut label = || {
        let label = LabelId(next_label);
        next_label += 1;
        label
    };
    let span = function.span;
    let instructions = core::mem::take(&mut function.instructions);
    let mut out = Vec::with_capacity(instructions.len());
    // The targets of the regions open at each point, innermost last: each
    // is placed at the end of its region, after the code the region
    // protects, so that code keeps its place.
    let mut open = Vec::new();
    let mut instructions = instructions.into_iter().peekable();
    while let Some(instr) = instructions.next() {
        match instr {
            Instr::EnterRegion { mut catches } => {
                let target = label();
                // Ahead of a catch-all, which would otherwise take it first.
                let at = catches
                    .iter()
                    .position(|catch| matches!(catch, Catch::All { .. }))
                    .unwrap_or(catches.len());
                catches.insert(
                    at,
                    Catch::Tag {
                        tag: ControlTag::StackOverflow,
                        target,
                    },
                );
                open.push(target);
                out.push(Instr::EnterRegion { catches });
            }
            Instr::LeaveRegion => {
                if let Some(target) = open.pop() {
                    // Code that reaches the region's end goes on past the
                    // target; code that cannot has nothing to jump over. No
                    // code reaches the end of a region followed by a catch
                    // target, which only a throw enters.
                    let followed_by_target =
                        matches!(instructions.peek(), Some(Instr::CatchTarget { .. }));
                    let ended = followed_by_target
                        || matches!(
                            out.last(),
                            Some(
                                Instr::Return { .. }
                                    | Instr::Jump { .. }
                                    | Instr::Branch { .. }
                                    | Instr::Throw { .. }
                                    | Instr::Rethrow { .. }
                                    | Instr::Trap { .. }
                                    | Instr::SignalTypeError { .. }
                            )
                        );
                    let after = (!ended).then(&mut label);
                    let mut alloc = |kind| {
                        let reg = register_at(function.register_kinds.len());
                        function.register_kinds.push(kind);
                        reg
                    };
                    let exception = alloc(ValueKind::Exn);
                    let condition = alloc(ValueKind::Object(Some(class)));
                    if let Some(after) = after {
                        out.push(Instr::Jump { label: after, span });
                    }
                    out.extend([
                        Instr::CatchTarget {
                            label: target,
                            params: vec![exception],
                        },
                        Instr::MakeObject {
                            dst: condition,
                            class,
                            fields: Vec::new(),
                            span,
                        },
                        Instr::Signal {
                            dsts: Vec::new(),
                            condition,
                            span,
                        },
                        Instr::Trap {
                            trap: LokoTrap::StackOverflowResumed,
                            span,
                        },
                    ]);
                    if let Some(after) = after {
                        out.push(Instr::Label { label: after });
                    }
                }
                out.push(Instr::LeaveRegion);
            }
            instr => out.push(instr),
        }
    }
    function.instructions = out;
}

/// The expected type of a shift count: `limited(<integer>, min: 0, max: 31)`.
const fn shift_count_expected() -> TypeObject {
    range_expected(IntRange {
        min: Some(0),
        max: Some(31),
    })
}

/// The expected type of a check that an `<integer>` is in `range`, such as
/// `limited(<integer>, min: 0, max: 255)`: spelled out even when it equals
/// `<i32>`'s, since the checked value is an `<integer>`.
const fn range_expected(range: IntRange) -> TypeObject {
    TypeObject::limited(range)
}

/// The registers, labels and instructions of a function being lowered, for
/// code emitted both into bodies and into functions built without one,
/// such as thunks.
struct CodeBuffer<'a> {
    /// Kinds of r1 onward; a new register is the next one.
    register_kinds: &'a mut Vec<ValueKind>,
    /// The next unused label.
    next_label: &'a mut u32,
    /// The instructions so far.
    instructions: &'a mut Vec<Instr>,
}

impl CodeBuffer<'_> {
    fn alloc(&mut self, kind: ValueKind) -> Reg {
        let reg = register_at(self.register_kinds.len());
        self.register_kinds.push(kind);
        reg
    }

    fn label(&mut self) -> LabelId {
        let label = LabelId(*self.next_label);
        *self.next_label = self.next_label.saturating_add(1);
        label
    }

    /// Branches to `inside` when the `<integer>` in `value` is in `range`
    /// and to `outside` otherwise: one comparison and branch per bound.
    fn branch_on_range(
        &mut self,
        value: Reg,
        range: IntRange,
        inside: LabelId,
        outside: LabelId,
        span: Span,
    ) {
        let bounds = [
            range.min.map(|min| (min, sem::CompareOp::Ge)),
            range.max.map(|max| (max, sem::CompareOp::Le)),
        ];
        for (bound, op) in bounds.into_iter().flatten() {
            let constant = self.alloc(ValueKind::I64);
            let holds = self.alloc(ValueKind::Bool);
            let next = self.label();
            self.instructions.extend([
                Instr::ConstI64 {
                    dst: constant,
                    value: bound,
                    span,
                },
                Instr::I64Compare {
                    dst: holds,
                    op,
                    lhs: value,
                    rhs: constant,
                    span,
                },
                Instr::Branch {
                    cond: holds,
                    then_label: next,
                    else_label: outside,
                    span,
                },
                Instr::Label { label: next },
            ]);
        }
        self.instructions.push(Instr::Jump {
            label: inside,
            span,
        });
    }

    /// Checks that the `<integer>` in `value` is in a limited type's
    /// `range`, signalling `type_error` when it is not, and returns the
    /// register of the checked value.
    ///
    /// The check works on a copy of the value, so an operand that is a
    /// local's register keeps its value. A `use-value` replacement is
    /// written to the copy and the signal resumes at the test: unlike
    /// `<i32>`, whose register type establishes the range, an `<integer>`
    /// replacement may be outside it, so a bad one signals again.
    fn range_check(
        &mut self,
        value: Reg,
        range: IntRange,
        type_error: Box<TypeErrorSite>,
        span: Span,
    ) -> Reg {
        let checked = self.alloc(ValueKind::I64);
        let [test, outside, inside] = core::array::from_fn(|_| self.label());
        self.instructions.extend([
            Instr::Move {
                dst: checked,
                src: value,
                span,
            },
            Instr::Jump { label: test, span },
            Instr::Label { label: test },
        ]);
        self.branch_on_range(checked, range, inside, outside, span);
        self.instructions.extend([
            Instr::Label { label: outside },
            Instr::SignalTypeError {
                dst: checked,
                values: vec![checked],
                type_error,
                resume: test,
                span,
            },
            Instr::Label { label: inside },
        ]);
        checked
    }
}

/// Sorts check records by owner and site, one per site.
///
/// A constant that folds is lowered wherever it is read, so its sites can
/// be recorded more than once. Lowering a constant does not depend on where it
/// is read, so the copies agree; were they ever to differ, the site reports
/// the least change.
fn merge_check_records(mut checks: Vec<CheckCodegenRecord>) -> Vec<CheckCodegenRecord> {
    checks.sort_by_key(|record| (record.owner, record.site));
    let mut merged: Vec<CheckCodegenRecord> = Vec::with_capacity(checks.len());
    for record in checks {
        match merged.last_mut() {
            Some(last) if (last.owner, last.site) == (record.owner, record.site) => {
                if last.codegen != record.codegen {
                    last.codegen = CheckCodegen::Kept;
                }
            }
            _ => merged.push(record),
        }
    }
    merged.retain(|record| record.codegen != CheckCodegen::Kept);
    merged
}

/// The register whose kind is entry `index` of a function's register kinds.
///
/// Register zero is the tape effect register, so kinds start at r1 and a
/// function's inputs take the first registers.
fn register_at(index: usize) -> Reg {
    Reg(u32::try_from(index + 1).unwrap_or(u32::MAX))
}

fn invalid_semantic(message: &str) -> LowerError {
    LowerError::InvalidSemantic {
        message: message.into(),
        span: None,
    }
}
