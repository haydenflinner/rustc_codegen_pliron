// SPDX-License-Identifier: Apache-2.0
// Copyright (c) The pliron contributors

//! Attributes are non-SSA data stored in [Operation](crate::operation::Operation)s.
//!
//! See [MLIR Attributes](https://mlir.llvm.org/docs/LangRef/#attributes).
//! These are similar in concept to [Properties](https://discourse.llvm.org/t/rfc-introducing-mlir-operation-properties/67846).
//! Attribute objects are boxed and not wrapped with [Ptr](crate::context::Ptr).
//! They are heavy (i.e., not just a pointer, handle or reference),
//! making clones potentially expensive.
//!
//! PLIRON: [Operation](crate::operation::Operation) attribute
//! dictionaries store [AttrInstId] handles interned in
//! [Context::attr_store](crate::context::Context), deduplicated on
//! `hash_attr`/`eq_attr` — closer to MLIR's unique'd attributes than
//! upstream pliron's boxed-per-op model. Interned attributes are
//! immutable; edits are copy-on-write (clone, mutate, re-set).
//!
//! The [pliron_attr](pliron::derive::pliron_attr) proc macro from the
//! pliron-derive create can be used to implement [Attribute] for a rust type.
//!
//! Common semantics, API and behaviour of [Attribute]s are
//! abstracted into interfaces. Interfaces in pliron capture MLIR
//! functionality of both [Traits](https://mlir.llvm.org/docs/Traits/)
//! and [Interfaces](https://mlir.llvm.org/docs/Interfaces/).
//! Interfaces must all implement an associated function named `verify` with
//! the type [AttrInterfaceVerifier].
//!
//! Interfaces are rust Trait definitions annotated with the attribute macro
//! [attr_interface](pliron::derive::attr_interface). The attribute ensures that any
//! verifiers of super-interfaces are run prior to the verifier of this interface.
//! Note: Super-interface verifiers *may* run multiple times for the same attribute.
//!
//! [Attribute]s that implement an interface must annotate the implementation with
//! [attr_interface_impl](pliron::derive::attr_interface_impl) macro to ensure that
//! the interface verifier is automatically called during verification
//! and that a `&dyn Attribute` object can be [cast](attr_cast) into an interface object,
//! (or that it can be checked if the interface is [implemented](attr_impls))
//! with ease.
//!
//! Use [verify_attr] to verify an [Attribute] object.
//! This function verifies all interfaces implemented by the attribute, and then the attribute itself.
//! The attribute's verifier must explicitly invoke verifiers on any sub-objects it contains.
//!
//! [AttrObj]s can be downcasted to their concrete types using
//! [downcast_rs](https://docs.rs/downcast-rs/latest/downcast_rs/#example-without-generics).

use crate::{
    builtin::attr_interfaces::{OutlinedAttr, TypedAttrInterface},
    combine::{Parser, parser, token},
    common_traits::Verify,
    context::{Context, collect_deduped_interface_verifiers},
    dialect::{Dialect, DialectName},
    dyn_clone::DynClone,
    identifier::Identifier,
    impl_printable_for_display, input_err, input_error,
    irfmt::{
        parsers::{attr_parser, delimited_list_parser, spaced},
        printers::iter_with_sep,
    },
    location::Located,
    parsable::{IntoParseResult, Parsable, ParseResult, StateStream},
    printable::{self, Printable},
    result::Result,
    std_deps::sync::LazyLock,
    storage_uniquer::TypeValueHash,
    r#type::TypeHandle,
    utils::{
        table::{HMap, SmallMap},
        trait_cast::impls_trait_static,
    },
};
use alloc::{
    boxed::Box,
    
    string::{String, ToString},
    vec::Vec,
};
use core::{
    fmt::{Debug, Display},
    hash::{Hash, Hasher},
    ops::Deref,
};
use downcast_rs::{Downcast, impl_downcast};
use thiserror::Error;

/// Convenience type to easily print and parse key-value pairs in an [AttributeDict].
#[derive(Clone)]
struct AttributeDictKeyVal<'a> {
    key: &'a Identifier,
    val: &'a AttrObj,
}

impl<'a> Printable for AttributeDictKeyVal<'a> {
    fn fmt(
        &self,
        ctx: &Context,
        state: &printable::State,
        f: &mut core::fmt::Formatter<'_>,
    ) -> core::fmt::Result {
        write!(f, "{}: {}", self.key, self.val.print(ctx, state))
    }
}

impl<'b> Parsable for AttributeDictKeyVal<'b> {
    type Arg = ();

    type Parsed = (Identifier, AttrObj);

    fn parse<'a>(
        state_stream: &mut StateStream<'a>,
        _arg: Self::Arg,
    ) -> ParseResult<'a, Self::Parsed> {
        (Identifier::parser(()), spaced(token(':')), attr_parser())
            .map(|(key, _, val)| (key, val))
            .parse_stream(state_stream)
            .into_result()
    }
}

impl Printable for AttributeDict {
    fn fmt(
        &self,
        ctx: &Context,
        state: &printable::State,
        f: &mut core::fmt::Formatter<'_>,
    ) -> core::fmt::Result {
        let key_vals: Vec<_> = self
            .iter(ctx)
            .map(|(key, val)| AttributeDictKeyVal { key, val })
            .collect();
        write!(
            f,
            "[{}]",
            iter_with_sep(key_vals.iter(), printable::ListSeparator::CharSpace(','))
                .print(ctx, state)
        )
    }
}

impl Parsable for AttributeDict {
    type Arg = ();
    type Parsed = Self;

    fn parse<'a>(
        state_stream: &mut StateStream<'a>,
        _arg: Self::Arg,
    ) -> ParseResult<'a, Self::Parsed> {
        delimited_list_parser('[', ']', ',', AttributeDictKeyVal::parser(()))
            .parse_stream(state_stream)
            .map(|key_vals| {
                let mut dict = AttributeDict::default();
                for (k, v) in key_vals {
                    dict.set_obj(&*state_stream.state.ctx, k, v);
                }
                dict
            })
            .into_result()
    }
}

/// PLIRON: a dense handle to an [AttrObj] interned in
/// [Context::attr_store](crate::context::Context). `AttributeDict`
/// entries hold these instead of a `Box<dyn Attribute>` per op — the
/// store deduplicates via `hash_attr`/`eq_attr`, so identical
/// attributes share one allocation and dict clones are index copies.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct AttrInstId(u32);

/// PLIRON: an interned [AttrObj] plus its lazily-computed list of
/// interface TypeIds it casts to (the `to`s registered for its
/// concrete type via `type_to_trait!`). Lets `attr_impls`-style queries
/// on dict entries resolve to a scan of a handful of TypeIds instead
/// of a caster-map hash probe.
pub(crate) struct AttrEntry {
    pub(crate) obj: AttrObj,
    ifaces: core::cell::OnceCell<Box<[core::any::TypeId]>>,
}

impl AttrEntry {
    /// The interface TypeIds this attribute casts to — computed once
    /// per unique attribute by scanning the (linkme-static) caster
    /// registry.
    fn ifaces(&self) -> &[core::any::TypeId] {
        self.ifaces.get_or_init(|| {
            // `as_any` must resolve through `&dyn Attribute`: calling it
            // on the `Box` hits `Downcast`'s blanket `impl<T: Any>` and
            // yields `Box<dyn Attribute>`'s TypeId, not the attr's.
            let tid = (*self.obj).as_any().type_id();
            crate::utils::trait_cast::iter_caster_pairs()
                .filter(|(from, _)| *from == tid)
                .map(|(_, to)| to)
                .collect()
        })
    }
}

/// PLIRON: intern `obj` in `ctx`'s attr store, deduplicating on
/// `hash_attr`/`eq_attr`.
// PLIRON: pub for cross-context body replication (`PLIRON_XCGU_SHARE`).
pub fn attr_intern(ctx: &Context, obj: AttrObj) -> AttrInstId {
    let hash = obj.hash_attr();
    let idx = ctx.attr_store.get_or_create_unique(
        AttrEntry {
            obj,
            ifaces: core::cell::OnceCell::new(),
        },
        hash,
        &|a: &AttrEntry, b: &AttrEntry| a.obj.eq_attr(&*b.obj),
    );
    AttrInstId(u32::try_from(idx).expect("attr store index overflow"))
}

/// PLIRON: measurement-only tallies behind `PLIRON_ATTR_STATS` — interning
/// hits/misses, dict sets and promotions, dumped at context drop. Atomics
/// cost ~1ns per event even when enabled; disabled they cost one relaxed
/// load of a false flag.
pub static ATTR_STATS_HIT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static ATTR_STATS_MISS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static ATTR_STATS_PROMOTE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
pub static ATTR_STATS_SET: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

#[inline]
pub(crate) fn attr_stats_on() -> bool {
    use core::sync::atomic::{AtomicU8, Ordering};
    static ON: AtomicU8 = AtomicU8::new(2);
    match ON.load(Ordering::Relaxed) {
        1 => true,
        0 => false,
        _ => {
            #[cfg(feature = "std")]
            let on = std::env::var_os("PLIRON_ATTR_STATS").is_some();
            #[cfg(not(feature = "std"))]
            let on = false;
            ON.store(on as u8, Ordering::Relaxed);
            on
        }
    }
}

/// PLIRON: measurement-only per-(key, attr-id) set counts behind
/// `PLIRON_ATTR_STATS` — a mutex'd table, contended but measurement-only.
#[cfg(feature = "std")]
static ATTR_KEY_STATS: LazyLock<std::sync::Mutex<alloc::collections::BTreeMap<(String, String), u64>>> =
    LazyLock::new(|| std::sync::Mutex::new(alloc::collections::BTreeMap::new()));

#[cfg(feature = "std")]
pub(crate) fn attr_stats_key(key: &Identifier, attr: AttrId) {
    let mut g = ATTR_KEY_STATS.lock().unwrap();
    *g.entry((key.to_string(), alloc::format!("{}", attr))).or_insert(0) += 1;
}

#[cfg(not(feature = "std"))]
pub(crate) fn attr_stats_key(_key: &Identifier, _attr: AttrId) {}

/// PLIRON: dump the per-(key, attr-id) table, most frequent first.
#[cfg(feature = "std")]
pub fn attr_stats_dump_keys() -> String {
    let g = ATTR_KEY_STATS.lock().unwrap();
    let mut rows: Vec<_> = g.iter().collect();
    rows.sort_by_key(|(_, c)| core::cmp::Reverse(**c));
    rows.iter()
        .map(|((k, a), c)| alloc::format!("{c} {k} <- {a}"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(not(feature = "std"))]
pub fn attr_stats_dump_keys() -> String {
    String::new()
}

/// PLIRON: intern `v` without boxing it on the hit path — probe the
/// store with the unboxed value first and box only on a miss. The
/// overwhelmingly common case (the attr value already exists in the
/// context: overflow-flag combinations, alignments, small integer
/// constants) then costs one hash + one probe + one `eq_attr`, with no
/// allocation and no drop of a temporary box.
pub(crate) fn intern_attr<T: Attribute>(ctx: &Context, v: T) -> AttrInstId {
    let hash = v.hash_attr();
    if let Some(idx) = ctx
        .attr_store
        .get(hash, &|e: &AttrEntry| v.eq_attr(&*e.obj))
    {
        if attr_stats_on() {
            ATTR_STATS_HIT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        }
        return AttrInstId(u32::try_from(idx).expect("attr store index overflow"));
    }
    if attr_stats_on() {
        ATTR_STATS_MISS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }
    attr_intern(ctx, AttrObj::from(v))
}

/// PLIRON: resolve `id` to its interned [AttrObj]. The reference
/// borrows `ctx`'s store, so it outlives any `Ref` borrow of the
/// containing [crate::operation::Operation].
// PLIRON: pub for cross-context body replication (`PLIRON_XCGU_SHARE`).
pub fn attr_get<'c>(ctx: &'c Context, id: AttrInstId) -> &'c AttrObj {
    &ctx.attr_store
        .unique_store
        .get(id.0 as usize)
        .expect("AttrInstId not in context attr store")
        .obj
}

/// PLIRON: does the interned attr `id` implement interface `T`?
/// Arena index + TypeId scan — no caster-map hash probe.
pub(crate) fn attr_impls_id<T: ?Sized + AttrInterfaceMarker + 'static>(
    ctx: &Context,
    id: AttrInstId,
) -> bool {
    ctx.attr_store
        .unique_store
        .get(id.0 as usize)
        .is_some_and(|e| e.ifaces().contains(&core::any::TypeId::of::<T>()))
}

/// PLIRON: `attr_should_outline` on an interned entry — the iface list
/// short-circuits the cast for the (common) non-outlined case.
pub(crate) fn attr_should_outline_id(ctx: &Context, id: AttrInstId) -> bool {
    attr_impls_id::<dyn OutlinedAttr>(ctx, id)
        && attr_cast::<dyn OutlinedAttr>(&**attr_get(ctx, id))
            .is_some_and(|attr| OutlinedAttr::outline(attr, ctx))
}

/// PLIRON: dict values are [AttrInstId] handles into the context attr
/// store, not per-op [AttrObj]s. Inline capacity 1: measured on syn,
/// dicts go straight from 1 to 3+ entries (no exactly-2 dicts — the
/// promotion count is identical at N=1 and N=2), so a larger inline
/// capacity would be pure memory cost with no spill reduction.
pub type AttributeDictContainer = SmallMap<Identifier, AttrInstId, 1>;

/// A dictionary of attributes, mapping keys to attribute objects.
///
/// PLIRON: values are interned per-[Context] handles; `PartialEq`/`Hash`
/// are handle equality and are only meaningful between dicts in the
/// same context.
#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct AttributeDict(pub AttributeDictContainer);

impl Hash for AttributeDict {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Sort by key so that the hash doesn't depend on insertion order.
        let mut entries: Vec<_> = self.0.iter().collect();
        entries.sort_by_key(|(k, _)| *k);
        entries.hash(state);
    }
}

impl AttributeDict {
    /// Get the interned [AttrObj] mapped to key `k`.
    pub fn get_obj<'c>(&self, ctx: &'c Context, k: &Identifier) -> Option<&'c AttrObj> {
        self.0.get(k).map(|&id| attr_get(ctx, id))
    }

    /// Get reference to attribute value that is mapped to key `k`.
    /// PLIRON: the reference is borrowed from `ctx`'s attr store, so it
    /// outlives any `Ref` borrow of the containing [crate::operation::Operation].
    pub fn get<'c, T: Attribute>(&self, ctx: &'c Context, k: &Identifier) -> Option<&'c T> {
        self.get_obj(ctx, k).and_then(|ao| ao.downcast_ref::<T>())
    }

    /// Reference to the attribute value (that is mapped to key `k`) as
    /// an interface reference.
    pub fn get_as<'c, T: ?Sized + AttrInterfaceMarker + 'static>(
        &self,
        ctx: &'c Context,
        k: &Identifier,
    ) -> Option<&'c T> {
        let &id = self.0.get(k)?;
        if !attr_impls_id::<T>(ctx, id) {
            return None;
        }
        attr_cast::<T>(&**attr_get(ctx, id))
    }

    /// Does the attribute mapped to `k` implement interface `T`?
    pub fn impls<T: ?Sized + AttrInterfaceMarker + 'static>(
        &self,
        ctx: &Context,
        k: &Identifier,
    ) -> bool {
        self.0
            .get(k)
            .is_some_and(|&id| attr_impls_id::<T>(ctx, id))
    }

    /// Set the attribute value for key `k`, interning it in `ctx`.
    /// PLIRON: `v` is boxed only when the store has no equal attribute
    /// yet — see [intern_attr].
    pub fn set<T: Attribute>(&mut self, ctx: &Context, k: Identifier, v: T) {
        if attr_stats_on() {
            ATTR_STATS_SET.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            attr_stats_key(&k, v.get_attr_id());
        }
        self.0.insert(k, intern_attr(ctx, v));
    }

    /// Set an already-boxed attribute object for key `k`, interning it.
    pub fn set_obj(&mut self, ctx: &Context, k: Identifier, v: AttrObj) {
        self.0.insert(k, attr_intern(ctx, v));
    }

    /// Remove the attribute mapped to key `k`, returning its handle.
    pub fn remove(&mut self, k: &Identifier) -> Option<AttrInstId> {
        self.0.remove(k)
    }

    /// The interned handle mapped to `k`.
    pub fn get_id(&self, k: &Identifier) -> Option<AttrInstId> {
        self.0.get(k).copied()
    }

    /// `(&key, &attr)` pairs; the attribute references borrow `ctx`'s
    /// attr store.
    pub fn iter<'c>(
        &self,
        ctx: &'c Context,
    ) -> impl Iterator<Item = (&'_ Identifier, &'c AttrObj)> {
        self.0.iter().map(|(k, &id)| (k, attr_get(ctx, id)))
    }

    /// Clone, but skip [Outlined](OutlinedAttr) attributes.
    /// PLIRON: ids are copied, not the attr objects — deduplication
    /// means equal attributes keep equal handles.
    pub fn clone_skip_outlined(&self, ctx: &Context) -> Self {
        self.0
            .iter()
            .filter(|(_, id)| !attr_should_outline_id(ctx, **id))
            .map(|(k, &id)| (k.clone(), id))
            .collect::<AttributeDictContainer>()
            .into()
    }
}

impl From<AttributeDictContainer> for AttributeDict {
    fn from(value: AttributeDictContainer) -> Self {
        AttributeDict(value)
    }
}

/// Basic functionality that every attribute in the IR must implement.
///
/// See [module](crate::attribute) documentation for more information.
pub trait Attribute: Printable + Verify + Downcast + Sync + Send + DynClone + Debug {
    /// Compute and get the hash for this instance of Self.
    /// Hash collisions can be a possibility.
    fn hash_attr(&self) -> TypeValueHash;

    /// Is self equal to an other Attribute?
    fn eq_attr(&self, other: &dyn Attribute) -> bool;

    /// Get an [Attribute]'s static name. This is *not* per instantnce.
    /// It is mostly useful for printing and parsing the attribute.
    fn get_attr_id(&self) -> AttrId;

    /// Same as [get_attr_id](Self::get_attr_id), but without the self reference.
    fn get_attr_id_static() -> AttrId
    where
        Self: Sized;

    #[doc(hidden)]
    /// Verify all interfaces implemented by this attribute.
    fn verify_interfaces(&self, ctx: &Context) -> Result<()>;

    /// Register this attribute's [AttrId] in the dialect it belongs to.
    fn register<A: Attribute>(ctx: &mut Context)
    where
        Self: Sized + Parsable<Arg = (), Parsed = A>,
    {
        let attr_parser: AttrParserFn = |parsable_state, &()| {
            Self::parse(parsable_state, ()).map(|(attr, r)| -> (AttrObj, _) { (Box::new(attr), r) })
        };
        let attrid = Self::get_attr_id_static();
        Dialect::register(ctx, &attrid.dialect).add_attr(attrid.clone(), attr_parser);
    }
}
impl_downcast!(Attribute);
dyn_clone::clone_trait_object!(Attribute);

/// [Attribute] objects are boxed and stored in the IR.
pub type AttrObj = Box<dyn Attribute>;

/// A storable function pointer to parse a specific [Attribute].
/// The [Attribute]'s [Dialect] maps an [AttrId] to such a parser.
pub(crate) type AttrParserFn = for<'a> fn(&mut StateStream<'a>, &'a ()) -> ParseResult<'a, AttrObj>;

impl PartialEq for AttrObj {
    fn eq(&self, other: &Self) -> bool {
        (**self).eq_attr(&**other)
    }
}

impl<T: Attribute> From<T> for AttrObj {
    fn from(value: T) -> Self {
        Box::new(value)
    }
}

impl Eq for AttrObj {}

impl Hash for AttrObj {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(self.hash_attr().into());
    }
}

/// Print [AttrId] followed by the attribute itself.
///
/// This is generally used through `AttrObj as Printable`,
/// or `Box<dyn I> as Printable`.
/// ```
/// use pliron::{
///     attribute::AttrObj, builtin::attributes::StringAttr, context::Context,
///     printable::Printable,
/// };
/// let ctx = &Context::new();
///
/// let attr: AttrObj = Box::new(StringAttr::new("hello".to_string()));
/// assert_eq!(attr.disp(ctx).to_string(), r#"builtin.string "hello""#);
/// ```
pub fn fmt_attr_obj(
    attr: &dyn Attribute,
    ctx: &Context,
    state: &printable::State,
    f: &mut core::fmt::Formatter<'_>,
) -> core::fmt::Result {
    write!(f, "{} ", attr.get_attr_id())?;
    Printable::fmt(attr, ctx, state, f)
}

impl Printable for AttrObj {
    fn fmt(
        &self,
        ctx: &Context,
        state: &printable::State,
        f: &mut core::fmt::Formatter<'_>,
    ) -> core::fmt::Result {
        fmt_attr_obj(self.deref(), ctx, state, f)
    }
}

#[derive(Debug, Error)]
#[error("{provided} does not implement the attribute interface {interface}")]
pub struct AttrInterfaceCastErr {
    pub interface: String,
    pub provided: String,
}

/// Parse `Box<dyn I>`.
///
/// This is generally used through `<Box<dyn I>>::parser` and not directly.
/// ```
/// use pliron::{
///     builtin::{
///         attr_interfaces::TypedAttrInterface,
///         types::{IntegerType, Signedness},
///     },
///     context::Context,
///     parsable::{Parsable, parse_from_str},
/// };
/// let ctx = &mut Context::new();
///
/// // `Box<dyn TypedAttrInterface>` parses through this.
/// let parser = <Box<dyn TypedAttrInterface>>::parser(());
/// let attr = parse_from_str(parser, ctx, "builtin.integer <42: si64>")
///     .expect("An IntegerAttr has a type");
/// assert_eq!(attr.get_type(ctx), IntegerType::get(ctx, 64, Signedness::Signed).into());
///
/// // A string carries no type, so it isn't a `TypedAttrInterface`.
/// let parser = <Box<dyn TypedAttrInterface>>::parser(());
/// assert!(parse_from_str(parser, ctx, r#"builtin.string "hello""#).is_err());
/// ```
pub fn parse_attr_interface_obj<'a, I: ?Sized + AttrInterfaceMarker + 'static>(
    state_stream: &mut StateStream<'a>,
) -> ParseResult<'a, Box<I>> {
    let loc = state_stream.loc();
    let (attr, _) = attr_parser().parse_stream(state_stream).into_result()?;

    // The cast consumes the attribute, so name it for the error before casting.
    let provided = attr.get_attr_id();
    boxed_attr_cast::<I>(attr)
        .ok_or_else(|| {
            input_error!(
                loc,
                AttrInterfaceCastErr {
                    interface: core::any::type_name::<I>().to_string(),
                    provided: provided.to_string(),
                }
            )
        })
        .into_parse_result()
}

impl Parsable for AttrObj {
    type Arg = ();
    type Parsed = AttrObj;

    fn parse<'a>(
        state_stream: &mut StateStream<'a>,
        _arg: Self::Arg,
    ) -> ParseResult<'a, Self::Parsed> {
        let loc = state_stream.loc();
        let attr_id_parser = spaced(AttrId::parser(()));

        let mut attr_parser = attr_id_parser.then(move |attr_id: AttrId| {
            let loc = loc.clone();
            combine::parser(move |parsable_state: &mut StateStream<'a>| {
                let state = &parsable_state.state;
                let dialect = state
                    .ctx
                    .dialects
                    .get(&attr_id.dialect)
                    .expect("Dialect name parsed but dialect isn't registered");
                let Some(attr_parser) = dialect.attributes.get(&attr_id) else {
                    input_err!(
                        loc.clone(),
                        "Unregistered attribute {}",
                        attr_id.disp(state.ctx)
                    )?
                };
                attr_parser(parsable_state, &())
            })
        });

        attr_parser.parse_stream(state_stream).into_result()
    }
}

/// Verify an [Attribute] object.
/// 1. Verify all interfaces implemented by this attribute.
/// 2. Verify the attribute itself.
pub fn verify_attr(attr: &dyn Attribute, ctx: &Context) -> Result<()> {
    // Verify all interfaces implemented by this attribute.
    attr.verify_interfaces(ctx)?;

    // Verify the attribute itself.
    Verify::verify(attr, ctx)
}

impl Verify for AttrObj {
    fn verify(&self, ctx: &Context) -> Result<()> {
        verify_attr(self.as_ref(), ctx)
    }
}

/// Marker trait for attribute interface trait objects.
///
/// This is auto-implemented by the `#[attr_interface]` macro for `dyn Interface`
/// objects and is used to restrict [attr_cast] and [attr_impls] to interface casts.
#[diagnostic::on_unimplemented(
    message = "`{Self}` not an attribute interface.",
    label = "If `{Self}` is a trait, annotate it with #[attr_interface] to be able to cast to it from a `&dyn Attribute`",
    note = "If you want to cast to a concrete `Attribute`, use `downcast_ref` instead."
)]
pub trait AttrInterfaceMarker {}

/// Cast reference to an [Attribute] object to an interface reference.
///
/// Right usage: cast to an interface trait object.
/// ```
/// use pliron::attribute::{Attribute, attr_cast};
/// use pliron::builtin::attr_interfaces::TypedAttrInterface;
///
/// fn right_cast(attr: &dyn Attribute) {
///     let _ = attr_cast::<dyn TypedAttrInterface>(attr);
/// }
/// ```
///
/// Casting to concrete [Attribute] types are intentionally rejected.
/// ```compile_fail
/// use pliron::attribute::{Attribute, attr_cast};
/// use pliron::builtin::attributes::IntegerAttr;
///
/// fn wrong_cast(attr: &dyn Attribute) {
///     let _ = attr_cast::<IntegerAttr>(attr);
/// }
/// ```
/// Use [downcast_rs](https://docs.rs/downcast-rs/latest/downcast_rs/#example-without-generics)
/// to cast to concrete [Attribute] types.
pub fn attr_cast<T: ?Sized + AttrInterfaceMarker + 'static>(attr: &dyn Attribute) -> Option<&T> {
    crate::utils::trait_cast::any_to_trait::<T>(attr.as_any())
}

/// Does this [Attribute] object implement interface `T`?
///
/// Right usage: query using an interface trait object.
/// ```
/// use pliron::attribute::{Attribute, attr_impls};
/// use pliron::builtin::attr_interfaces::TypedAttrInterface;
///
/// fn right_query(attr: &dyn Attribute) {
///     let _ = attr_impls::<dyn TypedAttrInterface>(attr);
/// }
/// ```
///
/// Querying with a concrete [Attribute] type is intentionally rejected.
/// ```compile_fail
/// use pliron::attribute::{Attribute, attr_impls};
/// use pliron::builtin::attributes::IntegerAttr;
///
/// fn wrong_query(attr: &dyn Attribute) {
///     let _ = attr_impls::<IntegerAttr>(attr);
/// }
/// ```
pub fn attr_impls<T: ?Sized + AttrInterfaceMarker + 'static>(attr: &dyn Attribute) -> bool {
    attr_cast::<T>(attr).is_some()
}

/// Should `attr` be printed outlined?
pub fn attr_should_outline(attr: &dyn Attribute, ctx: &Context) -> bool {
    attr_cast::<dyn OutlinedAttr>(attr).is_some_and(|attr| OutlinedAttr::outline(attr, ctx))
}

/// Does [Attribute] `A` implement interface `I`?
/// See also: [`attr_impls`].
///
/// Example:
/// ```
/// use pliron::attribute::{Attribute, attr_impls_static};
/// use pliron::builtin::attr_interfaces::{FloatAttr, TypedAttrInterface};
/// use pliron::builtin::attributes::IntegerAttr;
/// assert!(attr_impls_static::<IntegerAttr, dyn TypedAttrInterface>());
/// assert!(!attr_impls_static::<IntegerAttr, dyn FloatAttr>());
/// ```
pub fn attr_impls_static<A: Attribute, I: ?Sized + AttrInterfaceMarker + 'static>() -> bool {
    impls_trait_static::<A, I>()
}

/// Cast a boxed [Attribute] object to a boxed interface object.
///
/// Usage:
///
/// ```
/// use pliron::{
///     attribute::{Attribute, boxed_attr_cast},
///     builtin::{
///         attr_interfaces::{FloatAttr, TypedAttrInterface},
///         attributes::IntegerAttr,
///         types::{IntegerType, Signedness},
///     },
///     context::Context,
///     utils::apint::{APInt, bw},
/// };
/// let ctx = &Context::new();
///
/// let i64_ty = IntegerType::get(ctx, 64, Signedness::Signed);
/// let int_attr = || -> Box<dyn Attribute> {
///     Box::new(IntegerAttr::new(i64_ty, APInt::from_i64(42, bw(64))))
/// };
///
/// let typed = boxed_attr_cast::<dyn TypedAttrInterface>(int_attr())
///     .expect("IntegerAttr implements TypedAttrInterface");
/// assert_eq!(typed.get_type(ctx), i64_ty.into());
///
/// // IntegerAttr isn't a float attribute, so the cast fails.
/// assert!(boxed_attr_cast::<dyn FloatAttr>(int_attr()).is_none());
/// ```
///
/// Casting to concrete [Attribute] types are intentionally rejected.
/// ```compile_fail
/// use pliron::attribute::{Attribute, boxed_attr_cast};
/// use pliron::builtin::attributes::IntegerAttr;
///
/// fn wrong_cast(attr: Box<dyn Attribute>) {
///     let _ = boxed_attr_cast::<IntegerAttr>(attr);
/// }
/// ```
/// Use [downcast_rs](https://docs.rs/downcast-rs/latest/downcast_rs/#example-without-generics)
/// to cast to concrete [Attribute] types.
pub fn boxed_attr_cast<T: ?Sized + AttrInterfaceMarker + 'static>(
    attr: Box<dyn Attribute>,
) -> Option<Box<T>> {
    crate::utils::trait_cast::boxed_any_to_trait::<T>(attr as Box<dyn core::any::Any>)
}

/// If an [Attribute] impls [TypedAttrInterface], get its [Type](crate::type::Type).
///
/// ```
/// use pliron::{
///     attribute::attr_type,
///     builtin::{
///         attributes::{IntegerAttr, StringAttr},
///         types::{IntegerType, Signedness},
///     },
///     context::Context,
///     utils::apint::{APInt, bw},
/// };
/// let ctx = &Context::new();
///
/// let i64_ty = IntegerType::get(ctx, 64, Signedness::Signed);
/// let int_attr = IntegerAttr::new(i64_ty, APInt::from_i64(42, bw(64)));
/// assert_eq!(attr_type(&int_attr, ctx), Some(i64_ty.into()));
///
/// // A string carries no type.
/// assert!(attr_type(&StringAttr::new("hello".to_string()), ctx).is_none());
/// ```
pub fn attr_type(attr: &dyn Attribute, ctx: &Context) -> Option<TypeHandle> {
    attr_cast::<dyn TypedAttrInterface>(attr).map(|typed| typed.get_type(ctx))
}

#[derive(Clone, Hash, PartialEq, Eq)]
/// An [Attribute]'s name (not including it's dialect).
pub struct AttrName(Identifier);

impl AttrName {
    /// Create a new AttrName.
    pub fn try_new(name: &str) -> Result<AttrName> {
        Identifier::try_from(name).map(AttrName)
    }
}

impl_printable_for_display!(AttrName);

impl Display for AttrName {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl Parsable for AttrName {
    type Arg = ();
    type Parsed = AttrName;

    fn parse<'a>(
        state_stream: &mut crate::parsable::StateStream<'a>,
        _arg: Self::Arg,
    ) -> ParseResult<'a, Self::Parsed>
    where
        Self: Sized,
    {
        Identifier::parser(())
            .map(AttrName)
            .parse_stream(state_stream)
            .into()
    }
}

impl AsRef<str> for AttrName {
    fn as_ref(&self) -> &str {
        self.0.as_ref()
    }
}

impl AsRef<Identifier> for AttrName {
    fn as_ref(&self) -> &Identifier {
        &self.0
    }
}

impl From<Identifier> for AttrName {
    fn from(value: Identifier) -> Self {
        AttrName(value)
    }
}

impl From<AttrName> for Identifier {
    fn from(value: AttrName) -> Self {
        value.0
    }
}

impl TryFrom<&str> for AttrName {
    type Error = crate::result::Error;

    fn try_from(value: &str) -> Result<Self> {
        Identifier::try_from(value).map(AttrName)
    }
}

impl TryFrom<String> for AttrName {
    type Error = crate::result::Error;

    fn try_from(value: String) -> Result<Self> {
        Identifier::try_from(value).map(AttrName)
    }
}

/// A combination of a Attr's name and its dialect.
#[derive(Clone, Hash, PartialEq, Eq)]
pub struct AttrId {
    pub dialect: DialectName,
    pub name: AttrName,
}

impl_printable_for_display!(AttrId);

impl Display for AttrId {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}.{}", self.dialect, self.name)
    }
}

impl Parsable for AttrId {
    type Arg = ();
    type Parsed = AttrId;

    // Parses (but does not validate) a TypeId.
    fn parse<'a>(
        state_stream: &mut StateStream<'a>,
        _arg: Self::Arg,
    ) -> ParseResult<'a, Self::Parsed>
    where
        Self: Sized,
    {
        let mut parser = DialectName::parser(())
            .skip(parser::char::char('.'))
            .and(AttrName::parser(()))
            .map(|(dialect, name)| AttrId { dialect, name });
        parser.parse_stream(state_stream).into()
    }
}

/// Every attribute interface must have a function named `verify` with this type.
pub type AttrInterfaceVerifier = fn(&dyn Attribute, &Context) -> Result<()>;
/// Function returns the list of super verifiers, followed by a self verifier, for an interface.
pub type AttrInterfaceAllVerifiers = fn() -> Vec<AttrInterfaceVerifier>;

#[doc(hidden)]
/// An [Attribute] paired with an interface it implements
/// (specifically the verifiers (including super verifiers) for that interface).
type AttrInterfaceVerifierInfo = &'static [(core::any::TypeId, AttrInterfaceAllVerifiers)];

#[doc(hidden)]
#[cfg(not(target_family = "wasm"))]
pub mod statics {
    use super::*;

    #[::pliron::linkme::distributed_slice]
    pub static ATTR_INTERFACE_VERIFIERS: [AttrInterfaceVerifierInfo] = [..];

    pub(super) fn get_attr_interface_verifiers()
    -> impl Iterator<Item = &'static AttrInterfaceVerifierInfo> {
        ATTR_INTERFACE_VERIFIERS.iter()
    }
}
#[doc(hidden)]
#[cfg(not(target_family = "wasm"))]
pub use statics::ATTR_INTERFACE_VERIFIERS;

#[doc(hidden)]
#[cfg(target_family = "wasm")]
pub mod statics {
    use super::*;
    use crate::InventoryWrapper;

    ::pliron::inventory::collect!(InventoryWrapper<AttrInterfaceVerifierInfo>);

    pub(super) fn get_attr_interface_verifiers()
    -> impl Iterator<Item = &'static AttrInterfaceVerifierInfo> {
        ::pliron::inventory::iter::<InventoryWrapper<AttrInterfaceVerifierInfo>>().map(|llw| llw.0)
    }
}

#[doc(hidden)]
/// A map from every [Attribute] to its ordered (as per interface deps) list of interface verifiers.
/// An interface's super-interfaces are to be verified before it itself is.
pub static ATTR_INTERFACE_VERIFIERS_MAP: LazyLock<
    HMap<core::any::TypeId, Vec<AttrInterfaceVerifier>>,
> = LazyLock::new(|| collect_deduped_interface_verifiers(statics::get_attr_interface_verifiers()));
