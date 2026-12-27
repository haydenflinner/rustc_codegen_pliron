// SPDX-License-Identifier: Apache-2.0
// Copyright (c) The pliron contributors

//! Source location for different IR entities

use alloc::{
    boxed::Box,
    string::{String, ToString},
    vec::Vec,
};
use core::{
    fmt::Debug,
    hash::{Hash, Hasher},
};
use pliron_derive::{CloneIntoContext, StableHash};

use crate::{
    attribute::AttrObj,
    combine::{
        Parser, between, optional,
        parser::char::{spaces, string},
        stream::position::SourcePosition,
        token,
    },
    context::{Context, Ptr},
    graph::{
        walkers,
        walkers::{IRNode, WALKCONFIG_PREORDER_FORWARD},
    },
    impl_clone_into_context_for_clone, impl_printable_for_display,
    irbuild::decontext::{
        CloneIntoContext as CloneIntoContextTrait, StableHash as StableHashTrait,
    },
    irfmt::{
        parsers::{delimited_list_parser, quoted_string_parser, spaced},
        printers::{list_with_sep, quoted},
    },
    operation::Operation,
    parsable::Parsable,
    printable::{self, Printable},
    result::Result,
    std_deps::path::PathBuf,
    uniqued_any::{self, UniquedKey},
    utils::table::ISet,
};

/// Where is the source program?
#[derive(PartialEq, Eq, Clone, Copy, Debug, Hash)]
pub enum Source {
    /// Program being read from a file.
    File(UniquedKey<PathBuf>),
    /// Program is in memory.
    // TODO: Maybe have an `Rc` to the buffer?
    InMemory,
}

impl Source {
    /// Get a [Source] handle to the source specified by `path`.
    pub fn new_from_file(ctx: &Context, path: impl Into<PathBuf>) -> Self {
        Self::File(uniqued_any::save(ctx, path.into()))
    }
}

impl Printable for Source {
    fn fmt(
        &self,
        ctx: &Context,
        state: &printable::State,
        f: &mut core::fmt::Formatter<'_>,
    ) -> core::fmt::Result {
        match self {
            Source::File(path_key) => {
                let path = uniqued_any::get(ctx, *path_key).display().to_string();
                write!(f, "{}", quoted(&path).print(ctx, state))
            }
            Source::InMemory => write!(f, "<in-memory>"),
        }
    }
}

impl Parsable for Source {
    type Arg = ();

    type Parsed = Self;

    fn parse<'a>(
        state_stream: &mut crate::parsable::StateStream<'a>,
        _arg: Self::Arg,
    ) -> crate::parsable::ParseResult<'a, Self::Parsed> {
        enum Source {
            Filename(String),
            InMemory,
        }

        let mut parser = quoted_string_parser()
            .map(Source::Filename)
            .or(string("<in-memory>").map(|_| Source::InMemory));

        parser
            .parse_stream(state_stream)
            .map(|source| match source {
                Source::Filename(s) => Self::new_from_file(state_stream.state.ctx, s),
                Source::InMemory => Self::InMemory,
            })
            .into_result()
    }
}

impl StableHashTrait for Source {
    fn stable_hash(&self, ctx: &Context, mut state: &mut dyn Hasher) {
        core::mem::discriminant(self).hash(&mut state);
        match self {
            Source::File(key) => {
                // The key itself is just an index into `ctx`'s store; hash the
                // path it refers to instead.
                uniqued_any::get(ctx, *key).hash(&mut state);
            }
            Source::InMemory => (),
        }
    }
}

impl CloneIntoContextTrait for Source {
    fn clone_into_context(&self, src_ctx: &Context, dst_ctx: &mut Context) -> Result<Source> {
        Ok(match self {
            Source::File(key) => {
                let path = uniqued_any::get(src_ctx, *key).clone();
                Source::File(uniqued_any::save(dst_ctx, path))
            }
            Source::InMemory => Source::InMemory,
        })
    }
}

impl_clone_into_context_for_clone!(SourcePosition);
impl StableHashTrait for SourcePosition {
    fn stable_hash(&self, _ctx: &Context, mut state: &mut dyn Hasher) {
        self.line.hash(&mut state);
        self.column.hash(&mut state);
    }
}

/// Represents a (combination of) program source locations.
/// This captures more or less the functionality of MLIR's
/// [BuiltinLocationAttributes](https://mlir.llvm.org/docs/Dialects/Builtin/#location-attributes).
/// For simplicity, unlike in MLIR, [Location] is not extensible.
#[derive(PartialEq, Eq, Clone, Debug, Hash, StableHash, CloneIntoContext)]
pub enum Location {
    /// A [Source] along with a [position](SourcePosition) within it.
    /// This is same as MLIR's [FileLineColLoc](https://mlir.llvm.org/docs/Dialects/Builtin/#filelinecolloc).
    SrcPos { src: Source, pos: SourcePosition },
    /// A collection of other source locations.
    /// This is same as MLIR's [FusedLoc](https://mlir.llvm.org/docs/Dialects/Builtin/#fusedloc).
    Fused {
        metadata: Option<AttrObj>,
        locations: Vec<Location>,
    },
    /// Location with a name.
    /// See [NameLoc](https://mlir.llvm.org/docs/Dialects/Builtin/#nameloc).
    Named {
        name: String,
        child_loc: Box<Location>,
    },
    /// Connects the location of a callee with the location of the caller.
    /// See [CallSiteLoc](https://mlir.llvm.org/docs/Dialects/Builtin/#callsiteloc).
    CallSite {
        callee: Box<Location>,
        caller: Box<Location>,
    },
    /// Location unknown.
    /// See [UnknownLoc](https://mlir.llvm.org/docs/Dialects/Builtin/#unknownloc).
    Unknown,
    /// PLIRON: an index into a debug-location table the embedder keeps
    /// (rustc_codegen_pliron's per-CGU `State::dbg`). Copy-sized, so
    /// stamping every op with it costs no allocation.
    Dbg(u32),
}

/// PLIRON: pointer-width-sized tagged location stored on an
/// [Operation](crate::operation::Operation) and a
/// [BasicBlock](crate::basic_block::BasicBlock).
///
/// Representation (`AtomicPtr<Location>`, `size_of::<usize>()` —
/// 8 bytes on 64-bit hosts, 4 bytes on 32-bit/wasm32 hosts):
/// - null (`addr == 0`): `Location::Unknown`
/// - odd (`addr & 1 == 1`): inline `Location::Dbg((addr >> 1) as u32)` when
///   `i <= usize::MAX >> 1` (every `u32` on 64-bit hosts; `0..=0x7fff_ffff` on
///   32-bit hosts)
/// - non-null even (`addr != 0 && addr & 1 == 0`): owned `Box<Location>`
///   (used for non-`Dbg` variants, for `Dbg(i)` exceeding `usize::MAX >> 1`
///   on 32-bit hosts, and lazily promoted on first `&Location` borrow via
///   [`Self::as_ref`]). Sound because `align_of::<Location>() >= 2` and an
///   inline `odd -> even` promotion happens at most once while `&self` exists,
///   with deallocation only under `&mut self` (`Drop` / overwrite).
#[repr(transparent)]
pub(crate) struct CompactLoc(core::sync::atomic::AtomicPtr<Location>);

static UNKNOWN_LOC: Location = Location::Unknown;

const _: () = assert!(core::mem::size_of::<CompactLoc>() == core::mem::size_of::<usize>());
const _: () = assert!(core::mem::align_of::<Location>() >= 2);
// SAFETY: `CompactLoc` uniquely owns any boxed `Location` (and any lazy
// odd -> even promotion in `as_ref` uses Acquire/Release atomics).
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Option<Box<Location>>>();
};
unsafe impl Send for CompactLoc {}
unsafe impl Sync for CompactLoc {}

impl CompactLoc {
    pub(crate) const UNKNOWN: Self = Self(core::sync::atomic::AtomicPtr::new(core::ptr::null_mut()));

    #[inline]
    fn fits_inline_dbg(i: u32) -> bool {
        usize::try_from(i).is_ok_and(|v| v <= (usize::MAX >> 1))
    }

    #[inline]
    fn boxed(loc: Location) -> Self {
        let p = Box::into_raw(Box::new(loc));
        debug_assert!(!p.is_null() && (p.addr() & 1) == 0);
        Self(core::sync::atomic::AtomicPtr::new(p))
    }

    #[inline]
    pub(crate) fn from_loc(loc: Location) -> Self {
        match loc {
            Location::Unknown => Self::UNKNOWN,
            Location::Dbg(i) if Self::fits_inline_dbg(i) => Self(
                core::sync::atomic::AtomicPtr::new(core::ptr::without_provenance_mut(
                    ((i as usize) << 1) | 1,
                )),
            ),
            other => Self::boxed(other),
        }
    }

    #[inline]
    pub(crate) fn as_ref(&self) -> &Location {
        use core::sync::atomic::Ordering;
        let p = self.0.load(Ordering::Acquire);
        let addr = p.addr();
        if addr == 0 {
            &UNKNOWN_LOC
        } else if (addr & 1) == 0 {
            // SAFETY: non-null even pointers originate exclusively from `Box::into_raw`
            // and remain valid until `&mut self` drops or overwrites `self`.
            unsafe { &*p }
        } else {
            let boxed = Box::into_raw(Box::new(Location::Dbg((addr >> 1) as u32)));
            debug_assert!(!boxed.is_null() && (boxed.addr() & 1) == 0);
            match self
                .0
                .compare_exchange(p, boxed, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => unsafe { &*boxed },
                Err(cur) => {
                    unsafe {
                        drop(Box::from_raw(boxed));
                        &*cur
                    }
                }
            }
        }
    }

    #[inline]
    pub(crate) fn to_loc(&self) -> Location {
        let p = self.0.load(core::sync::atomic::Ordering::Acquire);
        let addr = p.addr();
        if addr == 0 {
            Location::Unknown
        } else if (addr & 1) == 1 {
            Location::Dbg((addr >> 1) as u32)
        } else {
            // SAFETY: non-null even pointers originate exclusively from `Box::into_raw`.
            unsafe { (*p).clone() }
        }
    }

    /// The `Dbg` index, 0 when there is none.
    #[inline]
    pub(crate) fn dbg(&self) -> u32 {
        let p = self.0.load(core::sync::atomic::Ordering::Acquire);
        let addr = p.addr();
        if (addr & 1) == 1 {
            (addr >> 1) as u32
        } else if addr == 0 {
            0
        } else {
            // SAFETY: non-null even pointers originate exclusively from `Box::into_raw`.
            // Handles boxed `Dbg(i)` fallback on 32-bit hosts or after `as_ref()`.
            match unsafe { &*p } {
                Location::Dbg(i) => *i,
                _ => 0,
            }
        }
    }
}

impl Clone for CompactLoc {
    #[inline]
    fn clone(&self) -> Self {
        let p = self.0.load(core::sync::atomic::Ordering::Acquire);
        let addr = p.addr();
        if addr == 0 || (addr & 1) == 1 {
            Self(core::sync::atomic::AtomicPtr::new(p))
        } else {
            // SAFETY: non-null even pointers originate exclusively from `Box::into_raw`.
            // Re-inlines `Location::Dbg(i)` if it had been promoted by `as_ref`.
            Self::from_loc(unsafe { (*p).clone() })
        }
    }
}

impl Drop for CompactLoc {
    #[inline]
    fn drop(&mut self) {
        let p = *self.0.get_mut();
        let addr = p.addr();
        if addr != 0 && (addr & 1) == 0 {
            // SAFETY: non-null even pointers originate exclusively from `Box::into_raw`.
            unsafe { drop(Box::from_raw(p)) };
        }
    }
}

impl Debug for CompactLoc {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let p = self.0.load(core::sync::atomic::Ordering::Acquire);
        let addr = p.addr();
        if addr == 0 {
            f.write_str("Unknown")
        } else if (addr & 1) == 1 {
            f.debug_tuple("Dbg").field(&((addr >> 1) as u32)).finish()
        } else {
            // SAFETY: non-null even pointers originate exclusively from `Box::into_raw`.
            f.debug_tuple("Other").field(unsafe { &*p }).finish()
        }
    }
}

impl Location {
    /// If the location is from exactly one source, get that source.
    pub fn source(&self) -> Option<Source> {
        let sources = self.sources();
        if sources.len() == 1 {
            sources.first().cloned()
        } else {
            None
        }
    }

    /// Get all sources that this location is associated with.
    pub fn sources(&self) -> Vec<Source> {
        let mut res = ISet::default();
        fn sources(loc: &Location, res: &mut ISet<Source>) {
            match loc {
                Location::SrcPos { src, pos: _ } => {
                    res.insert(*src);
                }
                Location::Fused {
                    metadata: _,
                    locations,
                } => {
                    for loc in locations {
                        sources(loc, res);
                    }
                }
                Location::Named { name: _, child_loc } => {
                    sources(child_loc, res);
                }
                Location::CallSite { callee, caller } => {
                    sources(callee, res);
                    sources(caller, res);
                }
                Location::Unknown | Location::Dbg(_) => (),
            }
        }
        sources(self, &mut res);
        res.into_iter().collect()
    }

    /// Is this unknown?
    pub fn is_unknown(&self) -> bool {
        matches!(self, Self::Unknown)
    }
}

impl Printable for Location {
    fn fmt(
        &self,
        ctx: &Context,
        state: &printable::State,
        f: &mut core::fmt::Formatter<'_>,
    ) -> core::fmt::Result {
        match self {
            Self::SrcPos { src, pos } => {
                write!(f, "{}: {}", src.print(ctx, state), pos)
            }
            Self::Fused {
                metadata,
                locations,
            } => {
                write!(f, "fused")?;
                if let Some(metadata) = metadata {
                    write!(f, "<{}>", metadata.print(ctx, state))?;
                }
                write!(
                    f,
                    "[{}]",
                    list_with_sep(locations, printable::ListSeparator::CharSpace(','))
                        .print(ctx, state),
                )
            }
            Self::Named { name, child_loc } => {
                write!(
                    f,
                    "name: {}, loc: ({})",
                    name.print(ctx, state),
                    child_loc.print(ctx, state)
                )
            }
            Self::CallSite { callee, caller } => {
                write!(
                    f,
                    "callsite({} at {})",
                    callee.print(ctx, state),
                    caller.print(ctx, state)
                )
            }
            Self::Unknown => write!(f, "?"),
            Self::Dbg(i) => write!(f, "dbg#{i}"),
        }
    }
}

impl Parsable for SourcePosition {
    type Arg = ();

    type Parsed = Self;

    fn parse<'a>(
        state_stream: &mut crate::parsable::StateStream<'a>,
        _arg: Self::Arg,
    ) -> crate::parsable::ParseResult<'a, Self::Parsed> {
        (
            string("line").skip(spaced(token(':'))),
            i32::parser(()).skip(spaced(token(','))),
            string("column").skip(spaced(token(':'))),
            i32::parser(()),
        )
            .parse_stream(state_stream)
            .map(|(_, line, _, column)| SourcePosition { line, column })
            .into_result()
    }
}

impl_printable_for_display!(SourcePosition);

impl Parsable for Location {
    type Arg = ();

    type Parsed = Self;

    fn parse<'a>(
        state_stream: &mut crate::parsable::StateStream<'a>,
        _arg: Self::Arg,
    ) -> crate::parsable::ParseResult<'a, Self::Parsed> {
        let src_pos_parser = (
            Source::parser(()).skip(spaced(token(':'))),
            SourcePosition::parser(()),
        )
            .map(|(src, pos)| Location::SrcPos { src, pos });

        let fused_parser = string("fused").skip(spaces()).with(
            (
                optional(between(token('<'), token('>'), spaced(AttrObj::parser(())))),
                delimited_list_parser('[', ']', ',', Location::parser(())),
            )
                .map(|(metadata, locations)| Location::Fused {
                    metadata,
                    locations,
                }),
        );

        let named_parser = (
            string("name").skip(spaced(token(':'))),
            quoted_string_parser().skip(spaced(token(','))),
            string("loc").skip(spaced(token(':'))),
            between(token('('), token(')'), Location::parser(())),
        )
            .map(|(_, name, _, child_loc)| Location::Named {
                name,
                child_loc: Box::new(child_loc),
            });

        let callsite_parser = string("callsite")
            .with(between(
                spaced(token('(')),
                spaced(token(')')),
                (
                    Location::parser(()).skip(spaced(string("at"))),
                    Location::parser(()),
                ),
            ))
            .map(|(callee, caller)| Location::CallSite {
                callee: Box::new(callee),
                caller: Box::new(caller),
            });

        let unknown_parser = token('?').map(|_| Location::Unknown);

        let mut parser = src_pos_parser
            .or(fused_parser)
            .or(named_parser)
            .or(callsite_parser)
            .or(unknown_parser);

        parser.parse_stream(state_stream).into_result()
    }
}

impl From<&Location> for Location {
    fn from(loc: &Location) -> Self {
        loc.clone()
    }
}

/// Recursively set the [Location] of every operation and block
/// nested within `op` to [Location::Unknown].
pub fn erase_locations(ctx: &Context, op: Ptr<Operation>) {
    walkers::uninterruptible::immutable::walk_op(
        ctx,
        &mut (),
        &WALKCONFIG_PREORDER_FORWARD,
        op,
        |ctx: &Context, _state: &mut (), node: IRNode| match node {
            IRNode::Operation(op) => {
                op.deref_mut(ctx).set_loc(Location::Unknown);
            }
            IRNode::BasicBlock(block) => {
                block.deref_mut(ctx).set_loc(Location::Unknown);
            }
            IRNode::Region(_) => {}
        },
    );
}

#[cfg(test)]
mod tests {
    use alloc::{format, string::ToString, vec};
    use expect_test::expect;

    use crate::{builtin::attributes::StringAttr, parsable::parse_from_str, result::ExpectOk};

    use super::*;

    fn parse_location(input: &str, ctx: &mut Context) -> Location {
        parse_from_str(Location::parser(()), ctx, input).expect_ok(ctx)
    }

    fn print_location(loc: &Location, ctx: &Context) -> String {
        format!("{}", loc.disp(ctx))
    }

    #[test]
    fn test_print_and_parse_srcpos_location() {
        let mut ctx = Context::default();
        let path = PathBuf::from("foo.mlir");
        let src = Source::new_from_file(&ctx, path.clone());
        let pos = SourcePosition {
            line: 42,
            column: 7,
        };
        let loc = Location::SrcPos { src, pos };

        let printed = print_location(&loc, &ctx);
        expect![[r#""foo.mlir": line: 42, column: 7"#]].assert_eq(&printed);

        let parsed = parse_location(&printed, &mut ctx);
        assert_eq!(parsed, loc);
    }

    #[test]
    fn test_print_and_parse_inmemory_srcpos_location() {
        let mut ctx = Context::default();
        let src = Source::InMemory;
        let pos = SourcePosition { line: 1, column: 2 };
        let loc = Location::SrcPos { src, pos };

        let printed = print_location(&loc, &ctx);
        expect![[r#"<in-memory>: line: 1, column: 2"#]].assert_eq(&printed);

        let parsed = parse_location(&printed, &mut ctx);
        assert_eq!(parsed, loc);
    }

    #[test]
    fn test_print_and_parse_fused_location() {
        let mut ctx = Context::default();
        let src = Source::InMemory;
        let pos = SourcePosition { line: 3, column: 4 };
        let loc1 = Location::SrcPos { src, pos };
        let loc2 = Location::Unknown;
        let fused = Location::Fused {
            metadata: None,
            locations: vec![loc1.clone(), loc2.clone()],
        };

        let printed = print_location(&fused, &ctx);
        expect![[r#"fused[<in-memory>: line: 3, column: 4, ?]"#]].assert_eq(&printed);

        let parsed = parse_location(&printed, &mut ctx);
        assert_eq!(parsed, fused);
    }

    #[test]
    fn test_print_and_parse_named_location() {
        let mut ctx = Context::default();
        let child = Location::Unknown;
        let named = Location::Named {
            name: "foo".to_string(),
            child_loc: Box::new(child.clone()),
        };

        let printed = print_location(&named, &ctx);
        expect![[r#"name: "foo", loc: (?)"#]].assert_eq(&printed);

        let parsed = parse_location(&printed, &mut ctx);
        assert_eq!(parsed, named);
    }

    #[test]
    fn test_print_and_parse_callsite_location() {
        let mut ctx = Context::default();
        let callee = Location::Unknown;
        let caller = Location::Unknown;
        let callsite = Location::CallSite {
            callee: Box::new(callee.clone()),
            caller: Box::new(caller.clone()),
        };

        let printed = print_location(&callsite, &ctx);
        expect![r#"callsite(? at ?)"#].assert_eq(&printed);

        let parsed = parse_location(&printed, &mut ctx);
        assert_eq!(parsed, callsite);
    }

    #[test]
    fn test_print_and_parse_unknown_location() {
        let mut ctx = Context::default();
        let loc = Location::Unknown;

        let printed = print_location(&loc, &ctx);
        expect![r#"?"#].assert_eq(&printed);

        let parsed = parse_location(&printed, &mut ctx);
        assert_eq!(parsed, loc);
    }

    #[test]
    fn test_print_and_parse_named_location_with_escapes() {
        let mut ctx = Context::default();
        let named = Location::Named {
            name: "a\"b\\c\nd\te\u{7f}".to_string(),
            child_loc: Box::new(Location::Unknown),
        };

        let printed = print_location(&named, &ctx);
        expect![[r#"name: "a\"b\\c\nd\te\u{7f}", loc: (?)"#]].assert_eq(&printed);

        let parsed = parse_location(&printed, &mut ctx);
        assert_eq!(parsed, named);
    }

    #[test]
    fn test_print_and_parse_srcpos_location_with_escapes() {
        let mut ctx = Context::default();
        let path = PathBuf::from("a\"b\\c.mlir");
        let src = Source::new_from_file(&ctx, path);
        let pos = SourcePosition { line: 1, column: 1 };
        let loc = Location::SrcPos { src, pos };

        let printed = print_location(&loc, &ctx);
        expect![[r#""a\"b\\c.mlir": line: 1, column: 1"#]].assert_eq(&printed);

        let parsed = parse_location(&printed, &mut ctx);
        assert_eq!(parsed, loc);
    }

    #[test]
    fn test_fused_with_metadata_print_and_parse() {
        let mut ctx = Context::default();

        let attr = StringAttr::new("testattr".to_string());
        let loc = Location::Fused {
            metadata: Some(Box::new(attr)),
            locations: vec![Location::Unknown],
        };

        let printed = print_location(&loc, &ctx);
        expect![[r#"fused<builtin.string "testattr">[?]"#]].assert_eq(&printed);

        let parsed = parse_location(&printed, &mut ctx);
        assert_eq!(parsed, loc);
    }

    #[test]
    fn test_compact_loc_roundtrip_and_size() {
        assert_eq!(
            core::mem::size_of::<CompactLoc>(),
            core::mem::size_of::<usize>()
        );
        assert!(core::mem::align_of::<Location>() >= 2);

        let u = CompactLoc::UNKNOWN;
        assert_eq!(u.to_loc(), Location::Unknown);
        assert_eq!(u.dbg(), 0);
        assert_eq!(u.clone().to_loc(), Location::Unknown);
        assert_eq!(alloc::format!("{u:?}"), "Unknown");

        for i in [0u32, 1, 42, 0x7fff_ffff, 0x8000_0000, u32::MAX] {
            let c = CompactLoc::from_loc(Location::Dbg(i));
            assert_eq!(c.to_loc(), Location::Dbg(i));
            assert_eq!(c.dbg(), i);
            let c2 = c.clone();
            assert_eq!(c2.to_loc(), Location::Dbg(i));
            assert_eq!(c2.dbg(), i);
            // Exercise the boxed `Dbg(i)` fallback path even on 64-bit hosts.
            let cb = CompactLoc::boxed(Location::Dbg(i));
            assert_eq!(cb.to_loc(), Location::Dbg(i));
            assert_eq!(cb.dbg(), i);
            assert_eq!(cb.clone().to_loc(), Location::Dbg(i));
        }

        let named = Location::Named {
            name: "fn_loc".to_string(),
            child_loc: Box::new(Location::Dbg(7)),
        };
        let cn = CompactLoc::from_loc(named.clone());
        assert_eq!(cn.to_loc(), named);
        assert_eq!(cn.dbg(), 0);
        let cn2 = cn.clone();
        assert_eq!(cn2.to_loc(), named);
        drop(cn);
        assert_eq!(cn2.to_loc(), named);
    }
}
