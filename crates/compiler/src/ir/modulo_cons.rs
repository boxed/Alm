//! Tail recursion modulo cons on the monomorphized IR, for the WasmGC backend.
//!
//! ```elm
//! map f xs =
//!     case xs of
//!         [] -> []
//!         x :: rest -> f x :: map f rest
//! ```
//!
//! The call `map` makes to itself is the last thing it does but for putting
//! `f x` in front of what comes back, so it recurses once per element and
//! conses on the way out. Rewritten to carry the front of its result along, it
//! is a loop:
//!
//! ```elm
//! map f xs =
//!     map$loop <no elements yet> f xs
//!
//! map$loop buf f xs =
//!     case xs of
//!         [] -> <buf, then> []
//!         x :: rest -> map$loop <buf with (f x) at the end> f rest
//! ```
//!
//! and the call to `map$loop` is a tail call, which the backend emits as one.
//! The last two things in angle brackets are kernels of the module [`BUF`],
//! which only this pass ever names: `push buf x` and `done buf tail`. The first
//! is `()`, which they take to mean a buffer nobody has had to make yet.
//!
//! The JS backend does the same to its own output (see
//! `generate::list_cursor::cons_onto_self`), where the loop is a `while` and
//! the buffer an array.

use std::rc::Rc;

use crate::ast::canonical as can;
use crate::data::Name;
use crate::reporting::annotation::Located;
use crate::reporting::Region;

use super::mono::{MonoProgram, TypedExpr, TypedFn, TypedKind};

/// The module the buffer kernels are in. Not a name an Elm module can have.
pub const BUF: &str = "$ListBuf";

/// The buffer's parameter. Not a name an Elm variable can have.
const BUF_PARAM: &str = "$buf";

/// Give every top-level function whose result is, somewhere in tail position,
/// a cons onto a call to itself, a twin that loops. `can_build` says whether
/// the backend can build a list of the given type from a buffer.
pub fn rewrite(program: &mut MonoProgram, can_build: &dyn Fn(&can::Type) -> bool) {
    if !crate::generate::list_cursor::modulo_cons_enabled() {
        return;
    }
    let mut twins = Vec::new();
    for function in &mut program.functions {
        if let Some(twin) = split(function, can_build) {
            twins.push(twin);
        }
    }
    program.functions.extend(twins);
}

fn buf_type() -> can::Type {
    can::Type::Type(BUF.into(), "Buf".into(), Rc::new(Vec::new()))
}

fn kernel(name: &str, tipe: can::Type, region: Region) -> TypedExpr {
    TypedExpr { tipe, kind: TypedKind::Foreign(BUF.into(), name.into()), region }
}

/// `a :: b :: f x y`, with `f x y` the function `own` calling itself with all
/// `arity` arguments: the elements in front, and the call's arguments.
fn cons_onto_self<'a>(
    expr: &'a TypedExpr,
    own: &Name,
    arity: usize,
) -> Option<(Vec<&'a TypedExpr>, &'a [TypedExpr])> {
    let mut heads = Vec::new();
    let mut at = expr;
    loop {
        match &at.kind {
            TypedKind::Binop(op, _, _, head, rest) if op.as_str() == "::" => {
                heads.push(&**head);
                at = rest;
            }
            TypedKind::Call(func, args)
                if !heads.is_empty() && is_own(func, own) && args.len() == arity =>
            {
                return Some((heads, args));
            }
            _ => return None,
        }
    }
}

fn is_own(func: &TypedExpr, own: &Name) -> bool {
    matches!(&func.kind, TypedKind::Global(name) if name == own)
}

/// Does `expr`, in tail position, cons onto a call of `own` to itself?
fn has_cons_tail_call(expr: &TypedExpr, own: &Name, arity: usize) -> bool {
    match &expr.kind {
        TypedKind::Binop(..) => cons_onto_self(expr, own, arity).is_some(),
        TypedKind::If(branches, otherwise) => {
            branches.iter().any(|(_, b)| has_cons_tail_call(b, own, arity))
                || has_cons_tail_call(otherwise, own, arity)
        }
        TypedKind::Let(_, body) => has_cons_tail_call(body, own, arity),
        TypedKind::Case(_, branches) => {
            branches.iter().any(|(_, b)| has_cons_tail_call(b, own, arity))
        }
        _ => false,
    }
}

/// If `function` conses onto itself in tail position, make it a call of a
/// looping twin and return the twin.
fn split(function: &mut TypedFn, can_build: &dyn Fn(&can::Type) -> bool) -> Option<TypedFn> {
    let arity = function.params.len();
    // The first function hands its parameters on by name.
    let names: Option<Vec<&Name>> = function
        .params
        .iter()
        .map(|(pattern, _)| match &pattern.value {
            can::Pattern_::Var(name) => Some(name),
            _ => None,
        })
        .collect();
    let names = names?;
    // What the function returns, from its own type: an expression's type is
    // not always filled in (a `case` has none).
    let mut returns = &function.tipe;
    for _ in 0..arity {
        match returns {
            can::Type::Lambda(_, result) => returns = result,
            _ => return None,
        }
    }
    let returns = returns.clone();
    if arity == 0
        || !has_cons_tail_call(&function.body, &function.mangled, arity)
        || !can_build(&returns)
    {
        return None;
    }
    let region = function.region;
    let twin_name: Name = format!("{}$loop", function.mangled).into();
    let twin_type = can::Type::Lambda(Rc::new(buf_type()), Rc::new(function.tipe.clone()));
    let twin_ref =
        || TypedExpr { tipe: twin_type.clone(), kind: TypedKind::Global(twin_name.clone()), region };
    let buf = || TypedExpr { tipe: buf_type(), kind: TypedKind::Local(BUF_PARAM.into()), region };

    let looping =
        Looping { own: &function.mangled, arity, returns: &returns, twin: &twin_ref, buf: &buf };
    let twin_body = looping.tail(&function.body);

    let mut twin_params = vec![(
        Located { region: Region::ZERO, value: can::Pattern_::Var(BUF_PARAM.into()) },
        buf_type(),
    )];
    twin_params.extend(function.params.iter().cloned());

    // No buffer yet: anything that is not one says so, and `()` is free.
    let mut first_args = vec![TypedExpr { tipe: buf_type(), kind: TypedKind::Unit, region }];
    first_args.extend(function.params.iter().zip(&names).map(|((_, tipe), name)| TypedExpr {
        tipe: tipe.clone(),
        kind: TypedKind::Local((*name).clone()),
        region,
    }));
    let first_body = TypedExpr {
        tipe: returns.clone(),
        kind: TypedKind::Call(Box::new(twin_ref()), first_args),
        region: function.body.region,
    };

    let twin = TypedFn {
        mangled: twin_name.clone(),
        original: function.original.clone(),
        module: function.module.clone(),
        tipe: twin_type.clone(),
        params: twin_params,
        body: twin_body,
        region,
    };
    function.body = first_body;
    Some(twin)
}

struct Looping<'a> {
    own: &'a Name,
    arity: usize,
    /// The type of list the function returns, which is what `done` builds.
    returns: &'a can::Type,
    twin: &'a dyn Fn() -> TypedExpr,
    buf: &'a dyn Fn() -> TypedExpr,
}

impl Looping<'_> {
    /// `expr`, which is in tail position of the function, as it reads in the
    /// twin: its result goes after what is in the buffer.
    fn tail(&self, expr: &TypedExpr) -> TypedExpr {
        let kind = match &expr.kind {
            TypedKind::If(branches, otherwise) => TypedKind::If(
                branches.iter().map(|(c, b)| (c.clone(), self.tail(b))).collect(),
                Box::new(self.tail(otherwise)),
            ),
            TypedKind::Let(decls, body) => TypedKind::Let(decls.clone(), Box::new(self.tail(body))),
            TypedKind::Case(scrutinee, branches) => TypedKind::Case(
                scrutinee.clone(),
                branches.iter().map(|(p, b)| (p.clone(), self.tail(b))).collect(),
            ),
            // The function calling itself and nothing more: round again, with
            // the buffer as it is.
            TypedKind::Call(func, args) if is_own(func, self.own) && args.len() == self.arity => {
                self.again((self.buf)(), args)
            }
            _ => match cons_onto_self(expr, self.own, self.arity) {
                // The elements go on the end of the buffer, in the order they
                // would have been worked out in.
                Some((heads, args)) => {
                    let mut buf = (self.buf)();
                    for head in heads {
                        let push_type = can::Type::Lambda(
                            Rc::new(buf_type()),
                            Rc::new(can::Type::Lambda(
                                Rc::new(head.tipe.clone()),
                                Rc::new(buf_type()),
                            )),
                        );
                        buf = TypedExpr {
                            tipe: buf_type(),
                            kind: TypedKind::Call(
                                Box::new(kernel("push", push_type, head.region)),
                                vec![buf, head.clone()],
                            ),
                            region: head.region,
                        };
                    }
                    self.again(buf, args)
                }
                // Anything else is where the list ends.
                None => {
                    let done_type = can::Type::Lambda(
                        Rc::new(buf_type()),
                        Rc::new(can::Type::Lambda(
                            Rc::new(self.returns.clone()),
                            Rc::new(self.returns.clone()),
                        )),
                    );
                    TypedKind::Call(
                        Box::new(kernel("done", done_type, expr.region)),
                        vec![(self.buf)(), expr.clone()],
                    )
                }
            },
        };
        TypedExpr { tipe: expr.tipe.clone(), kind, region: expr.region }
    }

    fn again(&self, buf: TypedExpr, args: &[TypedExpr]) -> TypedKind {
        let mut all = vec![buf];
        all.extend(args.iter().cloned());
        TypedKind::Call(Box::new((self.twin)()), all)
    }
}
