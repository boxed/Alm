//! Walking a list without building its tails.
//!
//! A list is chunks of a dense array, so the `rest` of `x :: rest` is not a
//! pointer that is already there, as it is in a linked list: it is a view of the
//! chunk from the next index on, and a view is an allocation. A function that
//! walks a list by hand paid one per element for it.
//!
//! It does not have to. Such a function seldom wants `rest` as a value; it
//! matches on it, or hands it to itself to be matched on. For those uses the two
//! things a view is made of are enough: the chunk and the index, a *cursor*.
//! Stepping a cursor is an add and a compare.
//!
//! This module is the reading of the program that decides where a cursor will
//! do. It works on the canonical tree, before any back end's representation:
//!
//! - [`uses`] says how a local that holds a list is used: as a cursor (a `case`
//!   that takes it apart, or an argument of a call the function makes to itself
//!   at a position that takes a cursor), or as a value.
//! - [`plan`] says which parameters of a function that calls itself are to be
//!   cursors, and whether the function needs a second entry that takes them.
//!
//! Nothing here can make a program wrong. A cursor can always be turned into
//! the list it stands for, at the price the view cost before, so a local this
//! reading gets wrong costs an allocation and no more.

use std::collections::HashSet;

use crate::ast::canonical as can;
use crate::data::Name;

/// `ALM_NO_LIST_CURSOR=1` compiles every list the way it was before cursors.
pub(crate) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("ALM_NO_LIST_CURSOR").is_err())
}

/// `ALM_NO_MODULO_CONS=1` leaves `x :: f rest` a call and not a loop.
pub(crate) fn modulo_cons_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("ALM_NO_MODULO_CONS").is_err())
}

/// How a function refers to itself.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SelfRef {
    TopLevel,
    Local,
}

pub(crate) fn is_self_ref(expr: &can::Expr, name: &Name, self_kind: SelfRef) -> bool {
    match (&expr.value, self_kind) {
        (can::Expr_::VarTopLevel(n), SelfRef::TopLevel) => n == name,
        (can::Expr_::VarLocal(n), SelfRef::Local) => n == name,
        _ => false,
    }
}

/// `a :: b :: f x y`, where `f x y` is the function calling itself with all its
/// arguments: the elements put in front of what the call returns, and the
/// call's arguments.
///
/// In tail position this is as good as a tail call. The function can put the
/// elements at the end of a list it is building and go round again, instead of
/// calling itself and adding them to the front of what comes back: tail
/// recursion modulo cons. A recursion a thousand deep becomes a loop, and one a
/// million deep stops being a stack overflow.
pub(crate) fn cons_onto_self<'a>(
    expr: &'a can::Expr,
    name: &Name,
    kind: SelfRef,
    arity: usize,
) -> Option<(Vec<&'a can::Expr>, &'a [can::Expr])> {
    let mut heads = Vec::new();
    let mut at = expr;
    loop {
        match &at.value {
            can::Expr_::Binop(op, _, _, head, rest) if op.as_str() == "::" => {
                heads.push(&**head);
                at = rest;
            }
            can::Expr_::Call(func, args)
                if !heads.is_empty() && is_self_ref(func, name, kind) && args.len() == arity =>
            {
                return Some((heads, args));
            }
            _ => return None,
        }
    }
}

/// The function whose body is being read: what a call to itself looks like,
/// and which of its parameters are cursors.
#[derive(Clone, Debug)]
pub(crate) struct Own {
    pub name: Name,
    pub kind: SelfRef,
    pub arity: usize,
    /// The parameters that are cursors, by index.
    pub positions: Vec<usize>,
    /// Whether there is an entry that takes the cursors as they are. Without
    /// one, only a call in tail position (a jump back to the top) can pass one.
    pub worker: bool,
    /// Whether `x :: f rest` in tail position is a jump back to the top too.
    pub modulo_cons: bool,
}

/// Which parameters of a function are cursors.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Plan {
    pub positions: Vec<usize>,
    /// The function calls itself with a cursor from somewhere other than tail
    /// position, so it needs an entry that takes one.
    pub worker: bool,
}

/// How a local that holds a list is used in an expression.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct Uses {
    /// Uses that a cursor serves as it is.
    pub cursor: u32,
    /// Uses that need the list as a value. Counted as written, so two uses in
    /// the two arms of an `if` are two.
    pub value: u32,
    /// One of the value uses is inside a nested function, which may run later
    /// and more than once.
    pub captured: bool,
}

enum Seen<'a> {
    Value(&'a Name, bool),
    Cursor(&'a Name),
    /// A name a pattern binds to the tail of a list.
    TailBound(&'a Name),
    /// A call of the function by itself with all its arguments, and whether it
    /// is in tail position.
    SelfCall(&'a [can::Expr], bool),
}

/// A `case` that takes a list apart: the kind that is compiled to a decision
/// tree over the list's cells, which can read them through a cursor.
pub(crate) fn takes_a_list_apart(branches: &[(can::Pattern, can::Expr)]) -> bool {
    fn is_list(pattern: &can::Pattern) -> bool {
        match &pattern.value {
            can::Pattern_::Cons(..) | can::Pattern_::List(_) => true,
            can::Pattern_::Alias(inner, _) => is_list(inner),
            _ => false,
        }
    }
    branches.len() >= 2 && branches.iter().any(|(p, _)| is_list(p))
}

fn tail_bound<'a>(pattern: &'a can::Pattern, on: &mut dyn FnMut(Seen<'a>)) {
    use can::Pattern_::*;
    match &pattern.value {
        Cons(head, tail) => {
            match &tail.value {
                Var(name) => on(Seen::TailBound(name)),
                Alias(_, name) => on(Seen::TailBound(&name.value)),
                _ => {}
            }
            tail_bound(head, on);
            tail_bound(tail, on);
        }
        List(items) => items.iter().for_each(|p| tail_bound(p, on)),
        Alias(inner, _) => tail_bound(inner, on),
        Tuple(a, b, rest) => {
            tail_bound(a, on);
            tail_bound(b, on);
            rest.iter().for_each(|p| tail_bound(p, on));
        }
        Ctor(_, _, _, args) => args.iter().for_each(|p| tail_bound(p, on)),
        Anything | Var(_) | Unit | Record(_) | Chr(_) | Str(_) | Int(_) => {}
    }
}

/// Reads `expr`, reporting every use of a local and every call the function
/// makes to itself. `tail` is whether `expr` is in tail position of the
/// function, `closure` whether it is inside a function nested in it.
///
/// What counts as tail position, and what as a nested function, has to be what
/// the generators mean by them: a `case`, `let` or `if` passes tail position on
/// to its branches, and nothing else does.
fn walk<'a>(
    expr: &'a can::Expr,
    tail: bool,
    closure: bool,
    own: Option<&Own>,
    on: &mut dyn FnMut(Seen<'a>),
) {
    use can::Expr_::*;
    let value = |e: &'a can::Expr, on: &mut dyn FnMut(Seen<'a>)| walk(e, false, closure, own, on);
    let to_itself = |args: &'a [can::Expr], tail: bool, on: &mut dyn FnMut(Seen<'a>)| {
        let own = own.unwrap();
        on(Seen::SelfCall(args, tail));
        for (i, arg) in args.iter().enumerate() {
            match &arg.value {
                VarLocal(name) if (tail || own.worker) && own.positions.contains(&i) => {
                    on(Seen::Cursor(name))
                }
                _ => value(arg, on),
            }
        }
    };
    match &expr.value {
        VarLocal(name) => on(Seen::Value(name, closure)),
        VarTopLevel(_) | VarForeign(..) | VarCtor(..) | Chr(_) | Str(_) | Int(_) | Float(_)
        | Accessor(_) | Unit | Shader(_) => {}
        List(items) => items.iter().for_each(|e| value(e, on)),
        Negate(inner) => value(inner, on),
        // The right of `||` or `&&` is all that is left to do once the left
        // has been looked at, so a call there is a tail call.
        Binop(op, _, _, left, right) if matches!(op.as_str(), "||" | "&&") => {
            value(left, on);
            walk(right, tail, closure, own, on);
        }
        Binop(_, _, _, left, right) => {
            let onto_self = match own {
                Some(own) if tail && !closure && own.modulo_cons => {
                    cons_onto_self(expr, &own.name, own.kind, own.arity)
                }
                _ => None,
            };
            match onto_self {
                Some((heads, args)) => {
                    heads.into_iter().for_each(|e| value(e, on));
                    to_itself(args, true, on);
                }
                None => {
                    value(left, on);
                    value(right, on);
                }
            }
        }
        Lambda(_, body) => walk(body, false, true, own, on),
        Call(func, args) => {
            let calls_itself = !closure
                && own.is_some_and(|own| {
                    is_self_ref(func, &own.name, own.kind) && args.len() == own.arity
                });
            if calls_itself {
                to_itself(args, tail, on);
            } else {
                value(func, on);
                args.iter().for_each(|e| value(e, on));
            }
        }
        If(branches, otherwise) => {
            for (condition, branch) in branches {
                value(condition, on);
                walk(branch, tail, closure, own, on);
            }
            walk(otherwise, tail, closure, own, on);
        }
        Let(decls, body) => {
            for decl in decls {
                match decl {
                    can::LetDecl::Def(def) => {
                        let function =
                            !def.args.is_empty() || matches!(def.body.value, Lambda(..));
                        walk(&def.body, false, closure || function, own, on);
                    }
                    can::LetDecl::Recursive(defs) => {
                        defs.iter().for_each(|def| walk(&def.body, false, true, own, on))
                    }
                    can::LetDecl::Destruct(_, bound) => value(bound, on),
                }
            }
            walk(body, tail, closure, own, on);
        }
        Case(scrutinee, branches) => {
            match &scrutinee.value {
                VarLocal(name) if !closure && takes_a_list_apart(branches) => {
                    on(Seen::Cursor(name))
                }
                _ => value(scrutinee, on),
            }
            for (pattern, branch) in branches {
                if !closure {
                    tail_bound(pattern, on);
                }
                walk(branch, tail, closure, own, on);
            }
        }
        Access(record, _) => value(record, on),
        Update(record, fields) => {
            value(record, on);
            fields.iter().for_each(|(_, e)| value(e, on));
        }
        Record(fields) => fields.iter().for_each(|(_, e)| value(e, on)),
        Tuple(a, b, rest) => {
            value(a, on);
            value(b, on);
            rest.iter().for_each(|e| value(e, on));
        }
    }
}

/// How `var` is used in `expr`, which is in tail position of `own` or is not.
pub(crate) fn uses(var: &Name, expr: &can::Expr, tail: bool, own: Option<&Own>) -> Uses {
    let mut found = Uses::default();
    walk(expr, tail, false, own, &mut |seen| match seen {
        Seen::Value(name, closure) if name == var => {
            found.value += 1;
            found.captured |= closure;
        }
        Seen::Cursor(name) if name == var => found.cursor += 1,
        _ => {}
    });
    found
}

/// Which parameters of the function `name`, with these parameters and this
/// body, are to be cursors: the ones the body takes apart with a `case`, if
/// some call it makes to itself is given the tail of a list for one of them.
pub(crate) fn plan(
    name: &Name,
    kind: SelfRef,
    args: &[can::Pattern],
    body: &can::Expr,
    modulo_cons: bool,
) -> Option<Plan> {
    if !enabled() {
        return None;
    }
    let params: Vec<Option<&Name>> = args
        .iter()
        .map(|arg| match &arg.value {
            can::Pattern_::Var(name) => Some(name),
            _ => None,
        })
        .collect();
    if params.iter().all(Option::is_none) {
        return None;
    }
    let own = Own {
        name: name.clone(),
        kind,
        arity: args.len(),
        positions: Vec::new(),
        worker: false,
        modulo_cons,
    };
    let mut taken_apart: HashSet<&Name> = HashSet::new();
    let mut tails: HashSet<&Name> = HashSet::new();
    let mut calls: Vec<(&[can::Expr], bool)> = Vec::new();
    walk(body, true, false, Some(&own), &mut |seen| match seen {
        Seen::Cursor(name) => {
            taken_apart.insert(name);
        }
        Seen::TailBound(name) => {
            tails.insert(name);
        }
        Seen::SelfCall(args, tail) => calls.push((args, tail)),
        Seen::Value(..) => {}
    });
    // A parameter the body takes apart is a cursor, and so is one handed on,
    // as it is, to where a cursor is taken: `interleave xs ys`, which calls
    // itself with `ys` first, takes both apart in turn.
    let param_at = |arg: &can::Expr| match &arg.value {
        can::Expr_::VarLocal(local) => params.iter().position(|p| *p == Some(local)),
        _ => None,
    };
    let mut cursor: Vec<bool> =
        params.iter().map(|p| p.is_some_and(|p| taken_apart.contains(p))).collect();
    loop {
        let mut grew = false;
        for (args, _) in &calls {
            for at in 0..args.len() {
                if let (true, Some(from)) = (cursor[at], param_at(&args[at])) {
                    grew |= !std::mem::replace(&mut cursor[from], true);
                }
            }
        }
        if !grew {
            break;
        }
    }
    let positions: Vec<usize> = (0..args.len()).filter(|&i| cursor[i]).collect();
    // Worth it only if some call is handed the tail of a list: that is the
    // view that no longer gets made.
    let tail_at = |args: &[can::Expr], i: usize| {
        matches!(&args[i].value, can::Expr_::VarLocal(local) if tails.contains(local))
    };
    if !calls.iter().any(|(args, _)| positions.iter().any(|&i| tail_at(args, i))) {
        return None;
    }
    let worker = calls.iter().any(|(args, tail)| {
        !tail
            && positions
                .iter()
                .any(|&i| tail_at(args, i) || param_at(&args[i]).is_some_and(|from| cursor[from]))
    });
    Some(Plan { positions, worker })
}
