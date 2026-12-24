//! `Maybe.map`, `Result.andThen`, `Tuple.mapBoth` and their like as the
//! `case` each is, and a `case` on a `case` as one, on the monomorphized IR:
//! for the WasmGC backend, what `lower::Lowerer::combinator` and [`fuse`] are
//! for the native one.
//!
//! ```elm
//! half i |> Maybe.andThen half |> Maybe.map (\x -> x + 1) |> Maybe.withDefault 0
//! ```
//!
//! is three calls of the runtime's, each handed a closure to call and each
//! but the last making a `Just` for the next to take apart. Written out and
//! joined it is
//!
//! ```elm
//! case half i of
//!     Just a ->
//!         case half a of
//!             Just x -> x + 1
//!             Nothing -> 0
//!     Nothing -> 0
//! ```
//!
//! with no closure (so the function it is in can take and give its numbers
//! as they are: see `wasmgc`'s `spec_fns`) and no `Just` but `half`'s.
//!
//! A lambda handed to one of them is written where it is called, its
//! parameters as the patterns of the branch. What a branch is given that it
//! has no pattern for is named with a `$c<n>`, which no Elm name is.
//!
//! Every argument is still worked out, and in the order written: one that is
//! not there to see (a default that is a call, the second `Maybe` of a
//! `map2`) is named by a `let` in front of the `case`.
//!
//! A function of the program that is given some of its arguments, `adder 1`,
//! and two functions joined, `f >> g`, are each written as the one function
//! they are, `\x -> adder 1 x` and `\x -> g (f x)`: a closure whose body
//! calls by name, where there was one the runtime applied an argument at a
//! time. See `Callee`.
//!
//! `ALM_NO_CASE_FUSE` turns it off.
//!
//! [`fuse`]: super::fuse

use std::collections::HashMap;
use std::rc::Rc;

use crate::ast::canonical as can;
use crate::data::Name;
use crate::reporting::{Located, Region};

use super::mono::{MonoProgram, TypedExpr, TypedFn, TypedKind, TypedLetDecl};

/// The most a branch can be made of and still be written out more than once.
const SMALL: usize = 16;

/// The most a function can be made of and still be written out where it is
/// called (see `Maker`).
const MAKER: usize = 40;

/// How many calls are written out in one function, at most.
const OPENED: usize = 64;

pub fn rewrite(program: &mut MonoProgram) {
    if !super::fuse::enabled() {
        return;
    }
    let arity: HashMap<Name, usize> =
        program.functions.iter().map(|function| (function.mangled.clone(), function.params.len())).collect();
    // A function after the ones it calls, so that what it calls is, where it
    // can be, a `Maker` by the time its calls are read.
    let mut makers: HashMap<Name, Maker> = HashMap::new();
    for at in callees_first(program) {
        let function = &mut program.functions[at];
        if shadows(function) {
            continue;
        }
        let mut pass = Pass {
            counter: 0,
            arity: &arity,
            known: Vec::new(),
            makers: &makers,
            active: Vec::new(),
            opened: 0,
            partials: Vec::new(),
        };
        let body = std::mem::replace(&mut function.body, unit(Region::ZERO));
        function.body = pass.expr(body);
        if let Some(mut maker) = Maker::of(function) {
            maker.total = pass.total(&function.body);
            makers.insert(function.mangled.clone(), maker);
        }
    }
}

/// The functions of the program, by where they are in it, each after the
/// ones it mentions (as far as that can be: of functions that mention each
/// other, one is first).
fn callees_first(program: &MonoProgram) -> Vec<usize> {
    let index: HashMap<&Name, usize> =
        program.functions.iter().enumerate().map(|(at, function)| (&function.mangled, at)).collect();
    fn mentioned(expr: &TypedExpr, index: &HashMap<&Name, usize>, out: &mut Vec<usize>) {
        if let TypedKind::Global(name) = &expr.kind {
            out.extend(index.get(name));
        }
        each_child(expr, &mut |child| mentioned(child, index, out));
    }
    let callees: Vec<Vec<usize>> = program
        .functions
        .iter()
        .map(|function| {
            let mut out = Vec::new();
            mentioned(&function.body, &index, &mut out);
            out
        })
        .collect();
    let mut reached = vec![false; callees.len()];
    let mut order = Vec::with_capacity(callees.len());
    for start in 0..callees.len() {
        if reached[start] {
            continue;
        }
        reached[start] = true;
        let mut stack = vec![(start, 0usize)];
        while let Some((at, next)) = stack.last_mut() {
            match callees[*at].get(*next) {
                Some(&callee) => {
                    *next += 1;
                    if !reached[callee] {
                        reached[callee] = true;
                        stack.push((callee, 0));
                    }
                }
                None => {
                    order.push(*at);
                    stack.pop();
                }
            }
        }
    }
    order
}

/// A small function that makes what it gives: `half x = if … then Just (x
/// // 2) else Nothing`, `pair i = ( i, i + 1 )`. Called where a `case` takes
/// the result apart, the call allocates what the `case` reads once and drops.
/// There the function is written out in place of the call (`open`), and the
/// `case` meets the constructor being made, which is then not made.
///
/// It is written out nowhere else, and only if the `case` does go away for
/// it: this is no general inliner (see `ir::inline` for why not).
struct Maker {
    /// The parameters, those that have a name.
    params: Vec<Option<Name>>,
    /// The body, as this pass left it.
    body: TypedExpr,
    /// Whether a call of it, with arguments that are there to be read, can
    /// do nothing but give a value (`Pass::total`).
    total: bool,
}

impl Maker {
    fn of(function: &TypedFn) -> Option<Maker> {
        if function.params.is_empty() {
            return None;
        }
        let params = function
            .params
            .iter()
            .map(|(pattern, _)| match &pattern.value {
                can::Pattern_::Var(name) => Some(Some(name.clone())),
                can::Pattern_::Anything => Some(None),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        let body = &function.body;
        let fit = makes(body) && plain(body, &function.mangled) && size(body) <= MAKER;
        fit.then(|| Maker { params, body: body.clone(), total: false })
    }
}

/// Whether a value is a constructor or a tuple being made.
fn made(value: &TypedExpr) -> bool {
    let counts = |ctor: &can::Ctor| !matches!(ctor.name.as_str(), "True" | "False");
    match &value.kind {
        TypedKind::Tuple(..) => true,
        TypedKind::Call(function, args) => {
            matches!(&function.kind, TypedKind::Ctor(_, _, ctor) if ctor.arity as usize == args.len() && counts(ctor))
        }
        TypedKind::Ctor(_, _, ctor) => ctor.arity == 0 && counts(ctor),
        _ => false,
    }
}

/// Whether an expression gives, one way through it at least, something it
/// makes there.
fn makes(expr: &TypedExpr) -> bool {
    match &expr.kind {
        TypedKind::Let(_, body) => makes(body),
        TypedKind::If(branches, otherwise) => branches.iter().any(|(_, then)| makes(then)) || makes(otherwise),
        TypedKind::Case(_, branches) => branches.iter().any(|(_, body)| makes(body)),
        _ => made(expr),
    }
}

/// Whether a body can be written out where its function is called: it does
/// not call the function, every name it gives can be given another
/// (`freshen`), and it has no function of its own (which would make a
/// function that had none one that has, and the code generator treats those
/// differently).
fn plain(expr: &TypedExpr, own: &Name) -> bool {
    fn renamable(pattern: &can::Pattern) -> bool {
        use can::Pattern_::*;
        match &pattern.value {
            Record(_) => false,
            Anything | Var(_) | Unit | Chr(_) | Str(_) | Int(_) => true,
            Alias(inner, _) => renamable(inner),
            Tuple(first, second, rest) => renamable(first) && renamable(second) && rest.iter().all(renamable),
            Ctor(_, _, _, args) | List(args) => args.iter().all(renamable),
            Cons(head, tail) => renamable(head) && renamable(tail),
        }
    }
    let here = match &expr.kind {
        TypedKind::Lambda(..) => false,
        TypedKind::Global(name) => name != own,
        TypedKind::Case(_, branches) => branches.iter().all(|(pattern, _)| renamable(pattern)),
        TypedKind::Let(decls, _) => decls.iter().all(|decl| match decl {
            TypedLetDecl::Def { params, .. } => params.is_empty(),
            TypedLetDecl::Destruct(pattern, _) => renamable(pattern),
            TypedLetDecl::Recursive(_) => false,
        }),
        _ => true,
    };
    let mut all = here;
    each_child(expr, &mut |child| all = all && plain(child, own));
    all
}

/// Whether a function gives a name to something where that name already
/// stands for something else: `half x = case … of Just x -> …`.
///
/// Elm does not allow it, and this compiler, so far, does. What is done here
/// moves an expression to under the names another one gives (a branch of a
/// `case` into the branches of the `case` it asks about, the subjects of a
/// `map2` into the branch for the one before), which leaves the expression
/// reading what it read only if none of those names is one it reads: only
/// if every name in the function stands for one thing. A function where one
/// does not is left as it was written.
fn shadows(function: &TypedFn) -> bool {
    fn names(pattern: &can::Pattern, out: &mut Vec<Name>) {
        use can::Pattern_::*;
        match &pattern.value {
            Anything | Unit | Chr(_) | Str(_) | Int(_) => {}
            Var(name) => out.push(name.clone()),
            Record(fields) => out.extend(fields.iter().map(|field| field.value.clone())),
            Alias(inner, name) => {
                names(inner, out);
                out.push(name.value.clone());
            }
            Tuple(first, second, rest) => {
                names(first, out);
                names(second, out);
                rest.iter().for_each(|pattern| names(pattern, out));
            }
            Ctor(_, _, _, args) | List(args) => args.iter().for_each(|pattern| names(pattern, out)),
            Cons(head, tail) => {
                names(head, out);
                names(tail, out);
            }
        }
    }
    // Adds the names to the ones that stand for something: whether one did
    // already.
    fn given(new: Vec<Name>, scope: &mut Vec<Name>) -> bool {
        let mut again = false;
        for name in new {
            again = again || scope.contains(&name);
            scope.push(name);
        }
        again
    }
    fn of(patterns: &[(can::Pattern, can::Type)]) -> Vec<Name> {
        let mut out = Vec::new();
        patterns.iter().for_each(|(pattern, _)| names(pattern, &mut out));
        out
    }
    fn decl_names(decl: &TypedLetDecl, out: &mut Vec<Name>) {
        match decl {
            TypedLetDecl::Def { name, .. } => out.push(name.clone()),
            TypedLetDecl::Destruct(pattern, _) => names(pattern, out),
            TypedLetDecl::Recursive(decls) => decls.iter().for_each(|decl| decl_names(decl, out)),
        }
    }
    fn inside(decl: &TypedLetDecl, scope: &mut Vec<Name>) -> bool {
        match decl {
            TypedLetDecl::Def { params, body, .. } => {
                let mark = scope.len();
                let found = given(of(params), scope) || walk(body, scope);
                scope.truncate(mark);
                found
            }
            TypedLetDecl::Destruct(_, value) => walk(value, scope),
            TypedLetDecl::Recursive(decls) => decls.iter().any(|decl| inside(decl, scope)),
        }
    }
    fn walk(expr: &TypedExpr, scope: &mut Vec<Name>) -> bool {
        let mark = scope.len();
        let found = match &expr.kind {
            TypedKind::Lambda(params, body) => given(of(params), scope) || walk(body, scope),
            TypedKind::Case(scrutinee, branches) => {
                walk(scrutinee, scope)
                    || branches.iter().any(|(pattern, body)| {
                        let mark = scope.len();
                        let mut new = Vec::new();
                        names(pattern, &mut new);
                        let found = given(new, scope) || walk(body, scope);
                        scope.truncate(mark);
                        found
                    })
            }
            TypedKind::Let(decls, body) => {
                let mut new = Vec::new();
                decls.iter().for_each(|decl| decl_names(decl, &mut new));
                given(new, scope) || decls.iter().any(|decl| inside(decl, scope)) || walk(body, scope)
            }
            _ => {
                let mut found = false;
                each_child(expr, &mut |child| found = found || walk(child, scope));
                found
            }
        };
        scope.truncate(mark);
        found
    }
    let mut scope = Vec::new();
    given(of(&function.params), &mut scope) || walk(&function.body, &mut scope)
}

struct Pass<'a> {
    /// Numbers the names made here, within the function.
    counter: usize,
    /// How many parameters each function of the program has.
    arity: &'a HashMap<Name, usize>,
    /// The locals a pattern has found to be of a constructor, in the
    /// branches being read: the name, and the constructor's index.
    known: Vec<(Name, u32)>,
    /// The functions that can be written out where they are called.
    makers: &'a HashMap<Name, Maker>,
    /// The ones being written out, which are not written out again inside
    /// themselves.
    active: Vec<Name>,
    /// How many have been, in this function.
    opened: usize,
    /// The locals in scope that a `let` gave a function short of arguments:
    /// the name, the function, the arguments it has (each there to be read
    /// again), and how many it is short of.
    partials: Vec<(Name, TypedExpr, Vec<TypedExpr>, usize)>,
}

/// A function value, as what a call of it is.
///
/// `adder 1 >> scaleThenAdd 2 5` called with `x` is `scaleThenAdd 2 5 (adder
/// 1 x)`: two calls that name what they call, where the value was a closure
/// around two more, each given its arguments one at a time by the runtime.
#[derive(Clone)]
enum Callee {
    /// A function that does nothing until it has `left` arguments more than
    /// `args`, which are there to be read whenever.
    Partial { function: TypedExpr, args: Vec<TypedExpr>, left: usize },
    /// A lambda: its body is written where it is called.
    Lambda(Vec<(can::Pattern, can::Type)>, TypedExpr),
    /// The first, and then the second on what it gives.
    Composed(Box<Callee>, Box<Callee>),
    /// `.name`, and its type.
    Field(Name, can::Type),
    /// Any other function, there to be read.
    Value(TypedExpr),
}

/// `>>` or `<<`.
fn composes(op: &Name, home: &Name) -> bool {
    matches!(op.as_str(), ">>" | "<<") && home.as_str() == "Basics"
}

/// The type of a function of `params` that gives a `result`.
fn function_type(params: &[can::Type], result: can::Type) -> can::Type {
    params.iter().rev().fold(result, |result, param| can::Type::Lambda(Rc::new(param.clone()), Rc::new(result)))
}

/// `expr` with the local `from` read as `to`.
fn rename(expr: TypedExpr, from: &Name, to: &Name) -> TypedExpr {
    match &expr.kind {
        TypedKind::Local(local) if local == from => {
            TypedExpr { tipe: expr.tipe, kind: TypedKind::Local(to.clone()), region: expr.region }
        }
        _ => map_children(expr, &mut |child| rename(child, from, to)),
    }
}

/// The `case` being moved inwards: its branches, and what it gives.
struct Outer<'a> {
    branches: &'a [(can::Pattern, TypedExpr)],
    tipe: &'a can::Type,
    region: Region,
}

/// What is to be seen of a value where a `case` asks about it.
enum Shape<'a> {
    /// A constructor being called with all its arguments.
    Made(u32, &'a [TypedExpr]),
    /// A local that a pattern of an enclosing branch found to be of this
    /// constructor.
    Tested(u32),
}

#[derive(PartialEq)]
enum Answer {
    Yes,
    No,
    Unknown,
}

/// The branch a value takes, and what the branch's pattern names of it.
struct Chosen {
    at: usize,
    binds: Vec<(Option<Name>, TypedExpr)>,
    /// The value is a local known to be of the pattern's constructor, and
    /// the pattern takes it apart: the branch stays a `case`, of one branch.
    narrow: bool,
}

const MAYBE: &str = "Maybe";
const RESULT: &str = "Result";

/// A constructor of `Maybe` or of `Result`: the first (`Just`, `Ok`) or the
/// second (`Nothing`, `Err`).
fn ctor(union: &str, which: usize) -> can::Ctor {
    let (name, arity) = match (union, which) {
        (MAYBE, 0) => ("Just", 1),
        (MAYBE, _) => ("Nothing", 0),
        (_, 0) => ("Ok", 1),
        _ => ("Err", 1),
    };
    can::Ctor { name: name.into(), index: which as u32, arity, num_ctors: 2 }
}

fn ctor_pattern(union: &str, which: usize, args: Vec<can::Pattern>, region: Region) -> can::Pattern {
    Located::new(region, can::Pattern_::Ctor(union.into(), union.into(), ctor(union, which), args))
}

/// The pattern of a constructor whatever it holds.
fn any_of(union: &str, which: usize, region: Region) -> can::Pattern {
    let ctor = ctor(union, which);
    let args = (0..ctor.arity).map(|_| Located::new(region, can::Pattern_::Anything)).collect();
    Located::new(region, can::Pattern_::Ctor(union.into(), union.into(), ctor, args))
}

fn var(name: &Name, region: Region) -> can::Pattern {
    Located::new(region, can::Pattern_::Var(name.clone()))
}

fn local(name: &Name, tipe: can::Type, region: Region) -> TypedExpr {
    TypedExpr { tipe, kind: TypedKind::Local(name.clone()), region }
}

fn unit(region: Region) -> TypedExpr {
    TypedExpr { tipe: can::Type::Unit, kind: TypedKind::Unit, region }
}

/// A value of `tipe` made by a constructor of `Maybe` or `Result`.
fn make(union: &str, which: usize, args: Vec<TypedExpr>, tipe: can::Type, region: Region) -> TypedExpr {
    let function = args
        .iter()
        .rev()
        .fold(tipe.clone(), |result, arg| can::Type::Lambda(Rc::new(arg.tipe.clone()), Rc::new(result)));
    let head = TypedExpr {
        tipe: function,
        kind: TypedKind::Ctor(union.into(), union.into(), ctor(union, which)),
        region,
    };
    if args.is_empty() {
        head
    } else {
        TypedExpr { tipe, kind: TypedKind::Call(Box::new(head), args), region }
    }
}

fn let_in(name: Name, value: TypedExpr, body: TypedExpr) -> TypedExpr {
    let (tipe, region) = (body.tipe.clone(), body.region);
    let decl = TypedLetDecl::Def { name, params: Vec::new(), body: value };
    TypedExpr { tipe, kind: TypedKind::Let(vec![decl], Box::new(body)), region }
}

/// `body` after `lets`, each in the scope of those before it.
fn wrap(lets: Vec<(Name, TypedExpr)>, body: TypedExpr) -> TypedExpr {
    lets.into_iter().rev().fold(body, |body, (name, value)| let_in(name, value, body))
}

/// The functions of elm/core that are written as the `case` each is, and how
/// many arguments each takes.
fn combinator_arity(module: &str, name: &str) -> Option<usize> {
    Some(match (module, name) {
        ("Maybe" | "Result", "map" | "andThen" | "withDefault") => 2,
        ("Maybe" | "Result", "map2") => 3,
        ("Maybe" | "Result", "map3") => 4,
        ("Maybe" | "Result", "map4") => 5,
        ("Maybe" | "Result", "map5") => 6,
        ("Result", "mapError" | "fromMaybe") => 2,
        ("Result", "toMaybe") => 1,
        ("Tuple", "first" | "second") => 1,
        ("Tuple", "pair" | "mapFirst" | "mapSecond") => 2,
        ("Tuple", "mapBoth") => 3,
        _ => return None,
    })
}

/// The types of the first `n` arguments of a function of type `tipe`, and
/// the type of what it gives for them.
fn peel(tipe: &can::Type, n: usize) -> Option<(Vec<can::Type>, can::Type)> {
    let mut args = Vec::with_capacity(n);
    let mut rest = tipe;
    for _ in 0..n {
        let can::Type::Lambda(arg, result) = rest else { return None };
        args.push((**arg).clone());
        rest = result;
    }
    Some((args, rest.clone()))
}

/// Whether `f` can be written as called with `n` arguments.
fn callable(f: &TypedExpr, n: usize) -> bool {
    matches!(&f.kind, TypedKind::Lambda(params, _) if params.len() == n) || peel(&f.tipe, n).is_some()
}

impl Pass<'_> {
    fn fresh(&mut self) -> Name {
        self.counter += 1;
        Name::from(format!("$c{}", self.counter))
    }

    fn expr(&mut self, expr: TypedExpr) -> TypedExpr {
        let TypedExpr { tipe, kind, region } = expr;
        match kind {
            TypedKind::Case(scrutinee, branches) => {
                let scrutinee = self.expr(*scrutinee);
                let branches = branches
                    .into_iter()
                    .map(|(pattern, body)| {
                        let before = self.known.len();
                        self.learn(&pattern);
                        let body = self.expr(body);
                        self.known.truncate(before);
                        (pattern, body)
                    })
                    .collect();
                self.case(scrutinee, branches, tipe, region)
            }
            TypedKind::Binop(op, home, name, left, right)
                if composes(&op, &home) && self.joins(&left) && self.joins(&right) =>
            {
                let mut lets = Vec::new();
                let whole = TypedExpr { tipe, kind: TypedKind::Binop(op, home, name, left, right), region };
                let callee = self.callee(whole, &mut lets);
                let function = self.function(callee, region);
                wrap(lets, function)
            }
            // Short of arguments, and nothing happens until it has them.
            TypedKind::Call(function, args) if self.short(&function, args.len()).is_some() => {
                let mut lets = Vec::new();
                let whole = TypedExpr { tipe, kind: TypedKind::Call(function, args), region };
                let callee = self.callee(whole, &mut lets);
                let function = self.function(callee, region);
                wrap(lets, function)
            }
            // A local that is such a function, given the rest.
            TypedKind::Call(function, args) if self.rest(&function, args.len()).is_some() => {
                let (function, mut all) = self.rest(&function, args.len()).unwrap();
                all.extend(args.into_iter().map(|arg| self.expr(arg)));
                TypedExpr { tipe, kind: TypedKind::Call(Box::new(function), all), region }
            }
            TypedKind::Call(function, args) => {
                let function = self.expr(*function);
                let args: Vec<TypedExpr> = args.into_iter().map(|arg| self.expr(arg)).collect();
                if let TypedKind::Foreign(module, name) = &function.kind {
                    let (module, name) = (module.as_str(), name.as_str());
                    if combinator_arity(module, name) == Some(args.len()) && writable(module, name, &args, &tipe) {
                        return self.combinator(module, name, args, tipe, region);
                    }
                }
                TypedExpr { tipe, kind: TypedKind::Call(Box::new(function), args), region }
            }
            TypedKind::Let(decls, body) => {
                let before = self.partials.len();
                let mut split = Vec::with_capacity(decls.len());
                for decl in decls {
                    self.decl(decl, &mut split);
                }
                let body = self.expr(*body);
                // A function short of arguments that was only ever called
                // with the rest: each call was written as the call it is, and
                // the function is not made.
                for (name, ..) in self.partials.drain(before..).rev() {
                    let own = |decl: &TypedLetDecl| matches!(decl, TypedLetDecl::Def { name: local, .. } if *local == name);
                    let inside = |decl: &TypedLetDecl| {
                        let mut found = false;
                        each_decl_child(decl, &mut |child| found = found || mentions(child, &name));
                        found
                    };
                    let used = mentions(&body, &name) || split.iter().any(|decl| !own(decl) && inside(decl));
                    if !used {
                        split.retain(|decl| !own(decl));
                    }
                }
                if split.is_empty() {
                    return body;
                }
                TypedExpr { tipe, kind: TypedKind::Let(split, Box::new(body)), region }
            }
            kind => map_children(TypedExpr { tipe, kind, region }, &mut |child| self.expr(child)),
        }
    }

    fn decl(&mut self, decl: TypedLetDecl, out: &mut Vec<TypedLetDecl>) {
        match decl {
            // `step = twice f`: `step x` is then `twice f x`.
            TypedLetDecl::Def { name, params, body }
                if params.is_empty()
                    && matches!(&body.kind, TypedKind::Call(function, args)
                        if self.short(function, args.len()).is_some()) =>
            {
                let region = body.region;
                let mut lets = Vec::new();
                let callee = self.callee(body, &mut lets);
                out.extend(lets.into_iter().map(|(name, body)| TypedLetDecl::Def { name, params: Vec::new(), body }));
                if let Callee::Partial { function, args, left } = &callee {
                    self.partials.push((name.clone(), function.clone(), args.clone(), *left));
                }
                out.push(TypedLetDecl::Def { name, params, body: self.function(callee, region) });
            }
            TypedLetDecl::Def { name, params, body } => {
                out.push(TypedLetDecl::Def { name, params, body: self.expr(body) })
            }
            TypedLetDecl::Recursive(decls) => {
                let mut inner = Vec::with_capacity(decls.len());
                for decl in decls {
                    self.decl(decl, &mut inner);
                }
                out.push(TypedLetDecl::Recursive(inner));
            }
            TypedLetDecl::Destruct(pattern, value) => {
                let value = self.expr(value);
                // `( a, b ) = pair i`, where `pair` makes the pair: its body
                // here, the names it gives beside this one, and no pair.
                if let (can::Pattern_::Tuple(..), TypedKind::Call(function, args)) = (&pattern.value, &value.kind) {
                    if let Some(name) = self.maker(function, args) {
                        let (lets, mut body) = self.inline(&name, args.clone());
                        let mut inner = Vec::new();
                        while let TypedKind::Let(decls, rest) = body.kind {
                            inner.extend(decls);
                            body = *rest;
                        }
                        if apart(&pattern, &body) {
                            out.extend(
                                lets.into_iter().map(|(name, body)| TypedLetDecl::Def { name, params: Vec::new(), body }),
                            );
                            out.extend(inner);
                            self.part(pattern, body, out);
                            return;
                        }
                    }
                }
                if apart(&pattern, &value) {
                    self.part(pattern, value, out);
                } else {
                    out.push(TypedLetDecl::Destruct(pattern, value));
                }
            }
        }
    }

    /// What a branch's pattern says about locals, for as long as the branch
    /// is being read: `(Err _) as r` that `r` is an `Err`.
    fn learn(&mut self, pattern: &can::Pattern) {
        if let can::Pattern_::Alias(inner, name) = &pattern.value {
            if let can::Pattern_::Ctor(_, _, ctor, _) = &inner.value {
                self.known.push((name.value.clone(), ctor.index));
            }
        }
    }

    // COMBINATORS

    /// The call of `module.name` with `args`, as the `case` it is. `tipe` is
    /// what the call gives. (`writable` has said the types are as expected.)
    fn combinator(
        &mut self,
        module: &str,
        name: &str,
        mut args: Vec<TypedExpr>,
        tipe: can::Type,
        region: Region,
    ) -> TypedExpr {
        let union = module;
        let mut lets: Vec<(Name, TypedExpr)> = Vec::new();
        let body = match (module, name) {
            (_, "withDefault") => {
                let subject = args.pop().unwrap();
                let default = args.pop().unwrap();
                let default = self.named(default, &mut lets);
                let held = self.fresh();
                let branches = vec![
                    (ctor_pattern(union, 0, vec![var(&held, region)], region), local(&held, tipe.clone(), region)),
                    (any_of(union, 1, region), default),
                ];
                self.case(subject, branches, tipe, region)
            }
            (MAYBE | RESULT, "map" | "andThen") => {
                let subject = args.pop().unwrap();
                let f = args.pop().unwrap();
                let (patterns, body) = self.applied(f, 1, &mut lets, region);
                let body = if name == "map" { make(union, 0, vec![body], tipe.clone(), region) } else { body };
                let branches =
                    vec![(ctor_pattern(union, 0, patterns, region), body), self.pass(union, 1, &tipe, region)];
                self.case(subject, branches, tipe, region)
            }
            (RESULT, "mapError") => {
                let subject = args.pop().unwrap();
                let f = args.pop().unwrap();
                let (patterns, body) = self.applied(f, 1, &mut lets, region);
                let branches = vec![
                    self.pass(union, 0, &tipe, region),
                    (ctor_pattern(union, 1, patterns, region), make(union, 1, vec![body], tipe.clone(), region)),
                ];
                self.case(subject, branches, tipe, region)
            }
            (RESULT, "toMaybe") => {
                let subject = args.pop().unwrap();
                let held = self.fresh();
                let of = type_args(&tipe)[0].clone();
                let branches = vec![
                    (
                        ctor_pattern(RESULT, 0, vec![var(&held, region)], region),
                        make(MAYBE, 0, vec![local(&held, of, region)], tipe.clone(), region),
                    ),
                    (any_of(RESULT, 1, region), make(MAYBE, 1, Vec::new(), tipe.clone(), region)),
                ];
                self.case(subject, branches, tipe, region)
            }
            (RESULT, "fromMaybe") => {
                let subject = args.pop().unwrap();
                let error = args.pop().unwrap();
                let error = self.named(error, &mut lets);
                let held = self.fresh();
                let of = type_args(&tipe)[1].clone();
                let branches = vec![
                    (
                        ctor_pattern(MAYBE, 0, vec![var(&held, region)], region),
                        make(RESULT, 0, vec![local(&held, of, region)], tipe.clone(), region),
                    ),
                    (any_of(MAYBE, 1, region), make(RESULT, 1, vec![error], tipe.clone(), region)),
                ];
                self.case(subject, branches, tipe, region)
            }
            (MAYBE | RESULT, _) => {
                // map2 to map5
                let mut subjects = args.split_off(1);
                let f = args.pop().unwrap();
                let (patterns, body) = self.applied(f, subjects.len(), &mut lets, region);
                // A later one is worked out whatever an earlier one is, so
                // it cannot wait in a branch unless it gives nothing away by
                // not being worked out.
                if !subjects[1..].iter().all(|subject| self.total(subject)) {
                    subjects = subjects.into_iter().map(|subject| self.named(subject, &mut lets)).collect();
                }
                let mut inner = make(union, 0, vec![body], tipe.clone(), region);
                for (subject, pattern) in subjects.into_iter().zip(patterns).rev() {
                    let branches = vec![
                        (ctor_pattern(union, 0, vec![pattern], region), inner),
                        self.pass(union, 1, &tipe, region),
                    ];
                    inner = self.case(subject, branches, tipe.clone(), region);
                }
                inner
            }
            ("Tuple", "pair") => {
                let second = args.pop().unwrap();
                let first = args.pop().unwrap();
                TypedExpr { tipe, kind: TypedKind::Tuple(Box::new(first), Box::new(second), None), region }
            }
            ("Tuple", "first" | "second") => {
                let subject = args.pop().unwrap();
                let held = self.fresh();
                let any = Located::new(region, can::Pattern_::Anything);
                let (first, second) = if name == "first" { (var(&held, region), any) } else { (any, var(&held, region)) };
                let pattern = Located::new(region, can::Pattern_::Tuple(Box::new(first), Box::new(second), Vec::new()));
                let branches = vec![(pattern, local(&held, tipe.clone(), region))];
                self.case(subject, branches, tipe, region)
            }
            ("Tuple", "mapFirst" | "mapSecond") => {
                let subject = args.pop().unwrap();
                let f = args.pop().unwrap();
                let (mut patterns, body) = self.applied(f, 1, &mut lets, region);
                let mapped = patterns.pop().unwrap();
                let kept = self.fresh();
                let can::Type::Tuple(first, second, None) = &tipe else { unreachable!("writable") };
                let (pattern, items) = if name == "mapFirst" {
                    ((mapped, var(&kept, region)), (body, local(&kept, (**second).clone(), region)))
                } else {
                    ((var(&kept, region), mapped), (local(&kept, (**first).clone(), region), body))
                };
                let pattern =
                    Located::new(region, can::Pattern_::Tuple(Box::new(pattern.0), Box::new(pattern.1), Vec::new()));
                let pair = TypedExpr {
                    tipe: tipe.clone(),
                    kind: TypedKind::Tuple(Box::new(items.0), Box::new(items.1), None),
                    region,
                };
                self.case(subject, vec![(pattern, pair)], tipe, region)
            }
            ("Tuple", _) => {
                // mapBoth
                let subject = args.pop().unwrap();
                let g = args.pop().unwrap();
                let f = args.pop().unwrap();
                let (mut first, first_body) = self.applied(f, 1, &mut lets, region);
                let (mut second, second_body) = self.applied(g, 1, &mut lets, region);
                let pattern = Located::new(
                    region,
                    can::Pattern_::Tuple(Box::new(first.pop().unwrap()), Box::new(second.pop().unwrap()), Vec::new()),
                );
                let pair = TypedExpr {
                    tipe: tipe.clone(),
                    kind: TypedKind::Tuple(Box::new(first_body), Box::new(second_body), None),
                    region,
                };
                self.case(subject, vec![(pattern, pair)], tipe, region)
            }
            _ => unreachable!("combinator_arity knows {module}.{name}"),
        };
        wrap(lets, body)
    }

    /// The branch for a constructor that a combinator hands on as it finds
    /// it: `Nothing -> Nothing`, and `(Err _) as r -> r`, which is the value
    /// that was there and not another like it.
    fn pass(&mut self, union: &str, which: usize, tipe: &can::Type, region: Region) -> (can::Pattern, TypedExpr) {
        if union == MAYBE {
            return (any_of(MAYBE, which, region), make(MAYBE, which, Vec::new(), tipe.clone(), region));
        }
        let whole = self.fresh();
        let pattern = can::Pattern_::Alias(Box::new(any_of(union, which, region)), Located::new(region, whole.clone()));
        (Located::new(region, pattern), local(&whole, tipe.clone(), region))
    }

    // FUNCTIONS SHORT OF ARGUMENTS, AND JOINED

    /// How many arguments more `function` takes than the `given` it is
    /// called with, if it is known to take more and to do nothing until it
    /// has them: a function of the program, or a constructor.
    fn left(&self, function: &TypedExpr, given: usize) -> Option<usize> {
        let arity = match &function.kind {
            TypedKind::Global(name) => *self.arity.get(name)?,
            TypedKind::Ctor(_, _, ctor) => ctor.arity as usize,
            _ => return None,
        };
        (given > 0 && arity > given && peel(&function.tipe, arity).is_some()).then(|| arity - given)
    }

    /// As `left`, and also for a local that a `let` gave such a function.
    fn short(&self, function: &TypedExpr, given: usize) -> Option<usize> {
        if let TypedKind::Local(name) = &function.kind {
            let (.., left) = self.partials.iter().rev().find(|(local, ..)| local == name)?;
            return (*left > given).then(|| *left - given);
        }
        self.left(function, given)
    }

    /// A local that is a function short of exactly `given` arguments: the
    /// function, and the arguments it has.
    fn rest(&self, function: &TypedExpr, given: usize) -> Option<(TypedExpr, Vec<TypedExpr>)> {
        let TypedKind::Local(name) = &function.kind else { return None };
        let (_, function, args, left) = self.partials.iter().rev().find(|(local, ..)| local == name)?;
        (*left == given).then(|| (function.clone(), args.clone()))
    }

    /// Whether `f`, one side of a `>>`, can be written as called with one
    /// argument: its type says what it takes and what it gives.
    fn joins(&self, f: &TypedExpr) -> bool {
        match &f.kind {
            TypedKind::Binop(op, home, _, left, right) if composes(op, home) => self.joins(left) && self.joins(right),
            _ => peel(&f.tipe, 1).is_some(),
        }
    }

    /// Whether reading `value` again, and later, is the same as reading it
    /// once where it is written. (A lambda is not: it is a closure made each
    /// time. Nor is a value of the program's, which is worked out where it is
    /// first wanted.)
    fn atom(&self, value: &TypedExpr) -> bool {
        match &value.kind {
            TypedKind::Int(_)
            | TypedKind::Float(_)
            | TypedKind::Str(_)
            | TypedKind::Chr(_)
            | TypedKind::Unit
            | TypedKind::Local(_)
            | TypedKind::Foreign(..)
            | TypedKind::Ctor(..) => true,
            TypedKind::Global(name) => self.arity.get(name).is_some_and(|arity| *arity > 0),
            _ => false,
        }
    }

    fn atomic(&mut self, value: TypedExpr, lets: &mut Vec<(Name, TypedExpr)>) -> TypedExpr {
        if self.atom(&value) {
            return value;
        }
        let name = self.fresh();
        let named = local(&name, value.tipe.clone(), value.region);
        lets.push((name, value));
        named
    }

    /// The function value `f` as what a call of it is. What has to be worked
    /// out to have the function (an argument it already has, a function that
    /// a call gives) is worked out once, in the order written: `lets`.
    fn callee(&mut self, f: TypedExpr, lets: &mut Vec<(Name, TypedExpr)>) -> Callee {
        let TypedExpr { tipe, kind, region } = f;
        match kind {
            TypedKind::Lambda(params, body) => Callee::Lambda(params, self.expr(*body)),
            TypedKind::Binop(op, home, _, left, right) if composes(&op, &home) => {
                let left = self.callee(*left, lets);
                let right = self.callee(*right, lets);
                match op.as_str() {
                    ">>" => Callee::Composed(Box::new(left), Box::new(right)),
                    _ => Callee::Composed(Box::new(right), Box::new(left)),
                }
            }
            TypedKind::Accessor(field) if peel(&tipe, 1).is_some() => Callee::Field(field, tipe),
            TypedKind::Call(function, args) if self.short(&function, args.len()).is_some() => {
                let left = self.short(&function, args.len()).unwrap();
                let found = match &function.kind {
                    TypedKind::Local(name) => self.partials.iter().rev().find(|(local, ..)| local == name),
                    _ => None,
                };
                let (function, mut all) = match found {
                    Some((_, function, given, _)) => (function.clone(), given.clone()),
                    None => (*function, Vec::new()),
                };
                for arg in args {
                    let arg = self.expr(arg);
                    all.push(self.atomic(arg, lets));
                }
                Callee::Partial { function, args: all, left }
            }
            kind => {
                let function = self.expr(TypedExpr { tipe, kind, region });
                Callee::Value(self.atomic(function, lets))
            }
        }
    }

    /// What `callee` takes first.
    fn takes(callee: &Callee) -> can::Type {
        let first = |tipe: &can::Type, n: usize| peel(tipe, n).expect("a function").0.pop().expect("an argument");
        match callee {
            Callee::Partial { function, args, .. } => first(&function.tipe, args.len() + 1),
            Callee::Lambda(params, _) => params[0].1.clone(),
            Callee::Composed(before, _) => Self::takes(before),
            Callee::Field(_, tipe) => first(tipe, 1),
            Callee::Value(function) => first(&function.tipe, 1),
        }
    }

    /// The call of `callee` with `arg`, which is written once in it.
    fn apply(&mut self, callee: Callee, arg: TypedExpr, region: Region) -> TypedExpr {
        match callee {
            Callee::Partial { function, mut args, left } => {
                args.push(arg);
                self.function(Callee::Partial { function, args, left: left - 1 }, region)
            }
            Callee::Lambda(mut params, body) => {
                let (first, _) = params.remove(0);
                let body = match params.is_empty() {
                    true => body,
                    false => {
                        let tipes: Vec<can::Type> = params.iter().map(|(_, tipe)| tipe.clone()).collect();
                        let tipe = function_type(&tipes, body.tipe.clone());
                        TypedExpr { tipe, kind: TypedKind::Lambda(params, Box::new(body)), region }
                    }
                };
                match (first.value, &arg.kind) {
                    // (No name is given twice in a function this pass reads.)
                    (can::Pattern_::Var(name), TypedKind::Local(given)) => rename(body, &name, given),
                    (can::Pattern_::Var(name), _) => let_in(name, arg, body),
                    (pattern, _) => {
                        let first = Located::new(first.region, pattern);
                        let tipe = body.tipe.clone();
                        let decl = TypedLetDecl::Destruct(first, arg);
                        TypedExpr { tipe, kind: TypedKind::Let(vec![decl], Box::new(body)), region }
                    }
                }
            }
            Callee::Composed(first, then) => {
                let inner = self.apply(*first, arg, region);
                self.apply(*then, inner, region)
            }
            Callee::Field(field, tipe) => {
                let (_, result) = peel(&tipe, 1).expect("a function");
                TypedExpr { tipe: result, kind: TypedKind::Access(Box::new(arg), field), region }
            }
            Callee::Value(function) => {
                let (_, result) = peel(&function.tipe, 1).expect("a function");
                TypedExpr { tipe: result, kind: TypedKind::Call(Box::new(function), vec![arg]), region }
            }
        }
    }

    /// `callee` as a function value: one closure, that calls by name.
    fn function(&mut self, callee: Callee, region: Region) -> TypedExpr {
        match callee {
            Callee::Partial { function, mut args, left } => {
                let (tipes, result) = peel(&function.tipe, args.len() + left).expect("a function");
                let params: Vec<(Name, can::Type)> =
                    tipes[args.len()..].iter().map(|tipe| (self.fresh(), tipe.clone())).collect();
                args.extend(params.iter().map(|(name, tipe)| local(name, tipe.clone(), region)));
                let call = TypedExpr { tipe: result.clone(), kind: TypedKind::Call(Box::new(function), args), region };
                if params.is_empty() {
                    return call;
                }
                let tipes: Vec<can::Type> = params.iter().map(|(_, tipe)| tipe.clone()).collect();
                let params = params.into_iter().map(|(name, tipe)| (var(&name, region), tipe)).collect();
                TypedExpr {
                    tipe: function_type(&tipes, result),
                    kind: TypedKind::Lambda(params, Box::new(call)),
                    region,
                }
            }
            Callee::Lambda(params, body) => {
                let tipes: Vec<can::Type> = params.iter().map(|(_, tipe)| tipe.clone()).collect();
                let tipe = function_type(&tipes, body.tipe.clone());
                TypedExpr { tipe, kind: TypedKind::Lambda(params, Box::new(body)), region }
            }
            Callee::Composed(..) => {
                let name = self.fresh();
                let takes = Self::takes(&callee);
                let body = self.apply(callee, local(&name, takes.clone(), region), region);
                TypedExpr {
                    tipe: function_type(std::slice::from_ref(&takes), body.tipe.clone()),
                    kind: TypedKind::Lambda(vec![(var(&name, region), takes)], Box::new(body)),
                    region,
                }
            }
            Callee::Field(field, tipe) => TypedExpr { tipe, kind: TypedKind::Accessor(field), region },
            Callee::Value(function) => function,
        }
    }

    /// `value` as something that can be written where it is wanted: itself
    /// when working it out is nothing, and otherwise a local that one of
    /// `lets` names it by.
    fn named(&mut self, value: TypedExpr, lets: &mut Vec<(Name, TypedExpr)>) -> TypedExpr {
        if self.at_hand(&value) {
            return value;
        }
        let name = self.fresh();
        let named = local(&name, value.tipe.clone(), value.region);
        lets.push((name, value));
        named
    }

    /// Whether `value` is there without anything being worked out.
    fn at_hand(&self, value: &TypedExpr) -> bool {
        match &value.kind {
            TypedKind::Int(_)
            | TypedKind::Float(_)
            | TypedKind::Str(_)
            | TypedKind::Chr(_)
            | TypedKind::Unit
            | TypedKind::Local(_)
            | TypedKind::Foreign(..)
            | TypedKind::Ctor(..)
            | TypedKind::Accessor(_)
            | TypedKind::Lambda(..) => true,
            // A function, and not a value that is worked out where it is
            // first wanted.
            TypedKind::Global(name) => self.arity.get(name).is_some_and(|arity| *arity > 0),
            _ => false,
        }
    }

    /// Whether working `value` out can do nothing but give a value: not
    /// crash, and not go on for ever. An answer of no is always right.
    fn total(&self, value: &TypedExpr) -> bool {
        // A type whose values are compared without reading anything that
        // could be a function (comparing those crashes).
        let simple = |tipe: &can::Type| match tipe {
            can::Type::Type(_, name, args) => {
                args.is_empty() && matches!(name.as_str(), "Int" | "Float" | "Char" | "String" | "Bool")
            }
            _ => false,
        };
        match &value.kind {
            TypedKind::Call(function, args) => {
                let known = match &function.kind {
                    TypedKind::Ctor(..) => true,
                    // By a number that is written there and is not 0.
                    TypedKind::Foreign(module, name) => {
                        module.as_str() == "Basics"
                            && matches!(name.as_str(), "modBy" | "remainderBy")
                            && matches!(args.first().map(|by| &by.kind), Some(TypedKind::Int(by)) if *by != 0)
                            && args.len() == 2
                    }
                    TypedKind::Global(name) => {
                        self.makers.get(name).is_some_and(|maker| maker.total && maker.params.len() == args.len())
                    }
                    _ => false,
                };
                known && args.iter().all(|arg| self.total(arg))
            }
            TypedKind::If(branches, otherwise) => {
                branches.iter().all(|(condition, then)| self.total(condition) && self.total(then))
                    && self.total(otherwise)
            }
            TypedKind::Let(decls, body) => {
                decls.iter().all(|decl| match decl {
                    TypedLetDecl::Def { params, body, .. } => params.is_empty() && self.total(body),
                    TypedLetDecl::Destruct(pattern, value) => irrefutable(pattern) && self.total(value),
                    TypedLetDecl::Recursive(_) => false,
                }) && self.total(body)
            }
            // (One of the branches is taken: the type checker saw to that.)
            TypedKind::Case(scrutinee, branches) => {
                self.total(scrutinee) && branches.iter().all(|(_, body)| self.total(body))
            }
            TypedKind::Tuple(first, second, third) => {
                self.total(first) && self.total(second) && third.as_ref().map_or(true, |third| self.total(third))
            }
            TypedKind::Record(fields) => fields.iter().all(|(_, field)| self.total(field)),
            TypedKind::Access(record, _) => self.total(record),
            TypedKind::Negate(of) => self.total(of),
            TypedKind::Binop(op, _, _, left, right) => {
                let known = match op.as_str() {
                    // (Dividing by 0 gives 0.)
                    "+" | "-" | "*" | "//" | "/" | "&&" | "||" => true,
                    "==" | "/=" | "<" | ">" | "<=" | ">=" => simple(&left.tipe),
                    _ => false,
                };
                known && self.total(left) && self.total(right)
            }
            _ => self.at_hand(value),
        }
    }

    /// The call of `f` with `n` arguments, as the body of a branch: the
    /// patterns that name the arguments there, and the call. A lambda is its
    /// own body, and its parameters the patterns.
    fn applied(
        &mut self,
        f: TypedExpr,
        n: usize,
        lets: &mut Vec<(Name, TypedExpr)>,
        region: Region,
    ) -> (Vec<can::Pattern>, TypedExpr) {
        let f = match f {
            TypedExpr { kind: TypedKind::Lambda(params, body), .. } if params.len() == n => {
                return (params.into_iter().map(|(pattern, _)| pattern).collect(), *body);
            }
            other => other,
        };
        let (tipes, result) = peel(&f.tipe, n).expect("callable");
        let names: Vec<Name> = (0..n).map(|_| self.fresh()).collect();
        let patterns = names.iter().map(|name| var(name, region)).collect();
        let mut args: Vec<TypedExpr> =
            names.iter().zip(tipes).map(|(name, tipe)| local(name, tipe, region)).collect();
        // `(+)` is the operator, which the backend works out as numbers.
        if let (2, TypedKind::Foreign(module, name)) = (n, &f.kind) {
            let op = match (module.as_str(), name.as_str()) {
                ("Basics", "add") => Some("+"),
                ("Basics", "sub") => Some("-"),
                ("Basics", "mul") => Some("*"),
                _ => None,
            };
            if let Some(op) = op {
                let right = Box::new(args.pop().unwrap());
                let left = Box::new(args.pop().unwrap());
                let kind = TypedKind::Binop(op.into(), module.clone(), name.clone(), left, right);
                return (patterns, TypedExpr { tipe: result, kind, region });
            }
        }
        let callee = match f {
            // `Maybe.andThen (parse options)`: the call `parse options x`.
            TypedExpr { kind: TypedKind::Call(function, given), tipe, region: at }
                if matches!(&function.kind, TypedKind::Global(name)
                    if self.arity.get(name) == Some(&(given.len() + n))) =>
            {
                let _ = (tipe, at);
                let mut all: Vec<TypedExpr> = given.into_iter().map(|arg| self.named(arg, lets)).collect();
                all.append(&mut args);
                return (patterns, TypedExpr { tipe: result, kind: TypedKind::Call(function, all), region });
            }
            other => self.named(other, lets),
        };
        (patterns, TypedExpr { tipe: result, kind: TypedKind::Call(Box::new(callee), args), region })
    }

    // A CASE ON A CASE

    fn shape<'e>(&self, value: &'e TypedExpr) -> Option<Shape<'e>> {
        let made = |ctor: &can::Ctor| !matches!(ctor.name.as_str(), "True" | "False");
        match &value.kind {
            TypedKind::Call(function, args) => match &function.kind {
                TypedKind::Ctor(_, _, ctor) if ctor.arity as usize == args.len() && made(ctor) => {
                    Some(Shape::Made(ctor.index, args))
                }
                _ => None,
            },
            TypedKind::Ctor(_, _, ctor) if ctor.arity == 0 && made(ctor) => Some(Shape::Made(ctor.index, &[])),
            TypedKind::Local(name) => {
                self.known.iter().rev().find(|(known, _)| known == name).map(|(_, index)| Shape::Tested(*index))
            }
            _ => None,
        }
    }

    /// A `case`, with its subject and its branches done already.
    fn case(
        &mut self,
        scrutinee: TypedExpr,
        branches: Vec<(can::Pattern, TypedExpr)>,
        tipe: can::Type,
        region: Region,
    ) -> TypedExpr {
        let outer = Outer { branches: &branches, tipe: &tipe, region };
        // With the functions that make the subject written out, if the
        // `case` then has somewhere to go.
        if self.opens(&scrutinee) {
            let opened = self.open(scrutinee.clone());
            if self.fits(&opened, &outer) {
                return self.push(opened, &outer);
            }
        }
        if self.fits(&scrutinee, &outer) {
            return self.push(scrutinee, &outer);
        }
        TypedExpr { tipe, kind: TypedKind::Case(Box::new(scrutinee), branches), region }
    }

    /// Whether the `case` is to move into `subject`: one of its branches is
    /// chosen somewhere there, and none that is not small is written twice.
    fn fits(&mut self, subject: &TypedExpr, outer: &Outer) -> bool {
        let mut uses = vec![0usize; outer.branches.len()];
        let mut seen = 0;
        self.count(subject, outer, &mut uses, &mut seen);
        seen > 0 && outer.branches.iter().zip(&uses).all(|((_, body), &uses)| uses < 2 || size(body) <= SMALL)
    }

    // FUNCTIONS THAT MAKE WHAT THEY GIVE

    /// The function called, if the call is one to write out: a `Maker`
    /// given all its arguments.
    fn maker(&self, function: &TypedExpr, args: &[TypedExpr]) -> Option<Name> {
        let TypedKind::Global(name) = &function.kind else { return None };
        let maker = self.makers.get(name)?;
        let free = self.opened < OPENED && !self.active.contains(name);
        (free && maker.params.len() == args.len()).then(|| name.clone())
    }

    /// Whether `subject` gets its value, somewhere, from a call `open`
    /// would write out.
    fn opens(&self, subject: &TypedExpr) -> bool {
        match &subject.kind {
            TypedKind::Let(_, body) => self.opens(body),
            TypedKind::If(branches, otherwise) => {
                branches.iter().any(|(_, then)| self.opens(then)) || self.opens(otherwise)
            }
            TypedKind::Case(_, branches) => branches.iter().any(|(_, body)| self.opens(body)),
            TypedKind::Call(function, args) => self.maker(function, args).is_some(),
            _ => false,
        }
    }

    /// `subject`, with the calls it gets its value from written out.
    fn open(&mut self, subject: TypedExpr) -> TypedExpr {
        let TypedExpr { tipe, kind, region } = subject;
        let kind = match kind {
            TypedKind::Let(decls, body) => TypedKind::Let(decls, Box::new(self.open(*body))),
            TypedKind::If(branches, otherwise) => TypedKind::If(
                branches.into_iter().map(|(condition, then)| (condition, self.open(then))).collect(),
                Box::new(self.open(*otherwise)),
            ),
            TypedKind::Case(scrutinee, branches) => TypedKind::Case(
                scrutinee,
                branches.into_iter().map(|(pattern, body)| (pattern, self.open(body))).collect(),
            ),
            TypedKind::Call(function, args) => match self.maker(&function, &args) {
                Some(name) => {
                    let (lets, body) = self.inline(&name, args);
                    self.active.push(name);
                    let body = self.open(body);
                    self.active.pop();
                    return wrap(lets, body);
                }
                None => TypedKind::Call(function, args),
            },
            kind => kind,
        };
        TypedExpr { tipe, kind, region }
    }

    /// The body of the maker `name` for these arguments, and in front of it
    /// the names for the arguments that need one: an argument that is a
    /// local is read where the parameter was. Every name the body gives is
    /// a new one, so nothing of the function it is written into is hidden
    /// by it, and nothing in it by what is moved into it.
    fn inline(&mut self, name: &Name, args: Vec<TypedExpr>) -> (Vec<(Name, TypedExpr)>, TypedExpr) {
        let makers = self.makers;
        let maker = &makers[name];
        self.opened += 1;
        let mut scope: Vec<(Name, Name)> = Vec::new();
        let mut lets = Vec::new();
        for (param, arg) in maker.params.iter().zip(args) {
            match (&arg.kind, param) {
                (TypedKind::Local(local), Some(param)) => scope.push((param.clone(), local.clone())),
                (TypedKind::Local(_), None) => {}
                _ => {
                    let fresh = self.fresh();
                    if let Some(param) = param {
                        scope.push((param.clone(), fresh.clone()));
                    }
                    lets.push((fresh, arg));
                }
            }
        }
        let mut body = maker.body.clone();
        self.freshen(&mut body, &mut scope);
        (lets, body)
    }

    /// Gives every name `expr` gives a new one, and reads the names in
    /// `scope` as what is beside them. (`plain` has said there is nothing
    /// here this cannot do.)
    fn freshen(&mut self, expr: &mut TypedExpr, scope: &mut Vec<(Name, Name)>) {
        match &mut expr.kind {
            TypedKind::Local(name) => {
                if let Some((_, new)) = scope.iter().rev().find(|(old, _)| old == name) {
                    *name = new.clone();
                }
            }
            TypedKind::Case(scrutinee, branches) => {
                self.freshen(scrutinee, scope);
                for (pattern, body) in branches {
                    let mark = scope.len();
                    self.freshen_pattern(pattern, scope);
                    self.freshen(body, scope);
                    scope.truncate(mark);
                }
            }
            TypedKind::Let(decls, body) => {
                let mark = scope.len();
                for decl in decls.iter_mut() {
                    match decl {
                        TypedLetDecl::Def { name, .. } => {
                            let fresh = self.fresh();
                            scope.push((std::mem::replace(name, fresh.clone()), fresh));
                        }
                        TypedLetDecl::Destruct(pattern, _) => self.freshen_pattern(pattern, scope),
                        TypedLetDecl::Recursive(_) => {}
                    }
                }
                for decl in decls.iter_mut() {
                    match decl {
                        TypedLetDecl::Def { body, .. } => self.freshen(body, scope),
                        TypedLetDecl::Destruct(_, value) => self.freshen(value, scope),
                        TypedLetDecl::Recursive(_) => {}
                    }
                }
                self.freshen(body, scope);
                scope.truncate(mark);
            }
            _ => {
                for child in super::inline::children_mut(expr) {
                    self.freshen(child, scope);
                }
            }
        }
    }

    fn freshen_pattern(&mut self, pattern: &mut can::Pattern, scope: &mut Vec<(Name, Name)>) {
        use can::Pattern_::*;
        match &mut pattern.value {
            Var(name) => {
                let fresh = self.fresh();
                scope.push((std::mem::replace(name, fresh.clone()), fresh));
            }
            Alias(inner, name) => {
                self.freshen_pattern(inner, scope);
                let fresh = self.fresh();
                scope.push((std::mem::replace(&mut name.value, fresh.clone()), fresh));
            }
            Tuple(first, second, rest) => {
                self.freshen_pattern(first, scope);
                self.freshen_pattern(second, scope);
                rest.iter_mut().for_each(|pattern| self.freshen_pattern(pattern, scope));
            }
            Ctor(_, _, _, args) | List(args) => args.iter_mut().for_each(|pattern| self.freshen_pattern(pattern, scope)),
            Cons(head, tail) => {
                self.freshen_pattern(head, scope);
                self.freshen_pattern(tail, scope);
            }
            Anything | Record(_) | Unit | Chr(_) | Str(_) | Int(_) => {}
        }
    }

    /// How often each of the outer branches would be written if the `case`
    /// moved into `subject`, and at how many places (`seen`) one of them
    /// would be chosen there and then.
    fn count(&mut self, subject: &TypedExpr, outer: &Outer, uses: &mut [usize], seen: &mut usize) {
        match &subject.kind {
            TypedKind::Let(_, body) => self.count(body, outer, uses, seen),
            TypedKind::If(branches, otherwise) => {
                for (_, then) in branches {
                    self.count(then, outer, uses, seen);
                }
                self.count(otherwise, outer, uses, seen);
            }
            TypedKind::Case(_, branches) => {
                for (pattern, body) in branches {
                    let before = self.known.len();
                    self.learn(pattern);
                    self.count(body, outer, uses, seen);
                    self.known.truncate(before);
                }
            }
            _ => match self.choose(subject, outer.branches) {
                Some(chosen) => {
                    uses[chosen.at] += 1;
                    *seen += 1;
                }
                None => uses.iter_mut().for_each(|uses| *uses += 1),
            },
        }
    }

    /// The outer `case` on `subject`, moved to where `subject` gets its
    /// value.
    fn push(&mut self, subject: TypedExpr, outer: &Outer) -> TypedExpr {
        let TypedExpr { tipe, kind, region } = subject;
        let kind = match kind {
            TypedKind::Let(decls, body) => TypedKind::Let(decls, Box::new(self.push(*body, outer))),
            TypedKind::If(branches, otherwise) => TypedKind::If(
                branches.into_iter().map(|(condition, then)| (condition, self.push(then, outer))).collect(),
                Box::new(self.push(*otherwise, outer)),
            ),
            TypedKind::Case(scrutinee, branches) => TypedKind::Case(
                scrutinee,
                branches
                    .into_iter()
                    .map(|(pattern, body)| {
                        let before = self.known.len();
                        self.learn(&pattern);
                        let body = self.push(body, outer);
                        self.known.truncate(before);
                        (pattern, body)
                    })
                    .collect(),
            ),
            kind => {
                let leaf = TypedExpr { tipe, kind, region };
                return match self.choose(&leaf, outer.branches) {
                    Some(chosen) => self.taken(leaf, chosen, outer),
                    None => TypedExpr {
                        tipe: outer.tipe.clone(),
                        kind: TypedKind::Case(Box::new(leaf), outer.branches.to_vec()),
                        region: outer.region,
                    },
                };
            }
        };
        TypedExpr { tipe: outer.tipe.clone(), kind, region }
    }

    /// Which of `branches` the value `leaf` takes, if that is to be seen.
    fn choose(&self, leaf: &TypedExpr, branches: &[(can::Pattern, TypedExpr)]) -> Option<Chosen> {
        let shape = self.shape(leaf);
        let plain = matches!(
            leaf.kind,
            TypedKind::Tuple(..) | TypedKind::Local(_) | TypedKind::Int(_) | TypedKind::Chr(_) | TypedKind::Str(_)
        );
        if shape.is_none() && !plain {
            return None;
        }
        for (at, (pattern, _)) in branches.iter().enumerate() {
            let mut binds = Vec::new();
            match self.matches(pattern, leaf, &mut binds) {
                Answer::Yes => return Some(Chosen { at, binds, narrow: false }),
                Answer::No => {}
                Answer::Unknown => {
                    // A local known to be of the constructor this pattern is
                    // for, which nothing else of the pattern can turn away.
                    let ctor = match &pattern.value {
                        can::Pattern_::Ctor(_, _, ctor, args) if args.iter().all(irrefutable) => Some(ctor),
                        _ => None,
                    };
                    return match (&shape, ctor) {
                        (Some(Shape::Tested(index)), Some(ctor)) if *index == ctor.index => {
                            Some(Chosen { at, binds: Vec::new(), narrow: true })
                        }
                        _ => None,
                    };
                }
            }
        }
        None
    }

    /// Whether `value` is what `pattern` is for, with what the pattern names
    /// of it added to `binds`: each part of the value once, in the order the
    /// parts are worked out. (What is added for an answer other than yes is
    /// of no use.)
    fn matches(&self, pattern: &can::Pattern, value: &TypedExpr, binds: &mut Vec<(Option<Name>, TypedExpr)>) -> Answer {
        use can::Pattern_::*;
        let yes = |flag: bool| if flag { Answer::Yes } else { Answer::No };
        match &pattern.value {
            Anything | Unit => {
                binds.push((None, value.clone()));
                Answer::Yes
            }
            Var(name) => {
                binds.push((Some(name.clone()), value.clone()));
                Answer::Yes
            }
            // The whole of a value, named: only where the pattern inside
            // names no part of it, or the part would be worked out twice.
            Alias(inner, name) => {
                if !names_nothing(inner) {
                    return Answer::Unknown;
                }
                let answer = self.matches(inner, value, &mut Vec::new());
                if answer == Answer::Yes {
                    binds.push((Some(name.value.clone()), value.clone()));
                }
                answer
            }
            Ctor(_, _, ctor, patterns) => match self.shape(value) {
                Some(Shape::Made(index, args)) => {
                    if index != ctor.index {
                        Answer::No
                    } else if args.len() != patterns.len() {
                        Answer::Unknown
                    } else {
                        self.every(patterns.iter().zip(args.iter()), binds)
                    }
                }
                Some(Shape::Tested(index)) => {
                    if index != ctor.index {
                        Answer::No
                    } else if patterns.iter().all(|pattern| matches!(pattern.value, Anything)) {
                        Answer::Yes
                    } else {
                        Answer::Unknown
                    }
                }
                None => Answer::Unknown,
            },
            Tuple(first, second, rest) => match &value.kind {
                TypedKind::Tuple(a, b, c) if rest.len() == c.iter().count() => {
                    let patterns = [&**first, &**second].into_iter().chain(rest.iter());
                    let items = [&**a, &**b].into_iter().chain(c.iter().map(|c| &**c));
                    self.every(patterns.zip(items), binds)
                }
                _ => Answer::Unknown,
            },
            Int(wanted) => match &value.kind {
                TypedKind::Int(n) => yes(n == wanted),
                _ => Answer::Unknown,
            },
            Chr(wanted) => match &value.kind {
                TypedKind::Chr(c) => yes(c == wanted),
                _ => Answer::Unknown,
            },
            Str(wanted) => match &value.kind {
                TypedKind::Str(s) => yes(s == wanted),
                _ => Answer::Unknown,
            },
            Record(_) | List(_) | Cons(..) => Answer::Unknown,
        }
    }

    fn every<'e>(
        &self,
        pairs: impl Iterator<Item = (&'e can::Pattern, &'e TypedExpr)>,
        binds: &mut Vec<(Option<Name>, TypedExpr)>,
    ) -> Answer {
        let mut all = Answer::Yes;
        for (pattern, value) in pairs {
            match self.matches(pattern, value, binds) {
                Answer::Yes => {}
                Answer::No => return Answer::No,
                Answer::Unknown => all = Answer::Unknown,
            }
        }
        all
    }

    /// The branch the value `leaf` takes, with what the branch's pattern
    /// names of the value named by a `let`.
    fn taken(&mut self, leaf: TypedExpr, chosen: Chosen, outer: &Outer) -> TypedExpr {
        let (pattern, body) = &outer.branches[chosen.at];
        let mut body = body.clone();
        if chosen.narrow {
            return TypedExpr {
                tipe: outer.tipe.clone(),
                kind: TypedKind::Case(Box::new(leaf), vec![(pattern.clone(), body)]),
                region: outer.region,
            };
        }
        // A name the pattern gives may be one a part of the value reads (the
        // two were written in different places, and are different things):
        // then every part is worked out first, under a name of its own.
        let given: Vec<&Name> = chosen.binds.iter().filter_map(|(name, _)| name.as_ref()).collect();
        let clash = chosen.binds.iter().any(|(_, value)| given.iter().any(|name| mentions(value, name)));
        let mut lets: Vec<(Option<Name>, TypedExpr)> = Vec::new();
        if clash {
            let mut names = Vec::new();
            for (name, value) in chosen.binds {
                if name.is_none() && self.total(&value) {
                    continue;
                }
                let temp = self.fresh();
                if let Some(name) = name {
                    names.push((Some(name), local(&temp, value.tipe.clone(), value.region)));
                }
                lets.push((Some(temp), value));
            }
            lets.extend(names);
        } else {
            lets = chosen.binds;
        }
        for (name, value) in lets.into_iter().rev() {
            let unread = match &name {
                Some(name) => !mentions(&body, name),
                None => true,
            };
            if unread && self.total(&value) {
                continue;
            }
            body = match name {
                // `let x = v in x` is `v`.
                Some(name) if matches!(&body.kind, TypedKind::Local(local) if *local == name) => {
                    TypedExpr { tipe: body.tipe, kind: value.kind, region: value.region }
                }
                Some(name) => let_in(name, value, body),
                None => {
                    let (tipe, region) = (body.tipe.clone(), body.region);
                    let decl = TypedLetDecl::Destruct(Located::new(region, can::Pattern_::Anything), value);
                    TypedExpr { tipe, kind: TypedKind::Let(vec![decl], Box::new(body)), region }
                }
            };
        }
        body
    }
}

/// Whether the types of a call of `module.name` are what `combinator` takes
/// them to be: they are, for a program that has been checked, and this is
/// what keeps a surprise from being a crash of the compiler.
fn writable(module: &str, name: &str, args: &[TypedExpr], tipe: &can::Type) -> bool {
    match (module, name) {
        (_, "withDefault") | ("Tuple", "pair" | "first" | "second") => true,
        ("Result", "toMaybe") => !type_args(tipe).is_empty(),
        ("Result", "fromMaybe") => type_args(tipe).len() == 2,
        ("Tuple", "mapBoth") => callable(&args[0], 1) && callable(&args[1], 1),
        ("Tuple", _) => callable(&args[0], 1) && matches!(tipe, can::Type::Tuple(_, _, None)),
        (_, "map" | "andThen" | "mapError") => callable(&args[0], 1),
        _ => callable(&args[0], args.len() - 1),
    }
}

fn type_args(tipe: &can::Type) -> &[can::Type] {
    match tipe {
        can::Type::Type(_, _, args) => args,
        _ => &[],
    }
}

/// Whether a pattern is one every value of its type is for.
fn irrefutable(pattern: &can::Pattern) -> bool {
    use can::Pattern_::*;
    match &pattern.value {
        Anything | Var(_) | Unit | Record(_) => true,
        Alias(inner, _) => irrefutable(inner),
        Tuple(first, second, rest) => irrefutable(first) && irrefutable(second) && rest.iter().all(irrefutable),
        Ctor(_, _, ctor, args) => ctor.num_ctors == 1 && args.iter().all(irrefutable),
        List(_) | Cons(..) | Chr(_) | Str(_) | Int(_) => false,
    }
}

/// Whether a pattern gives no name to anything.
fn names_nothing(pattern: &can::Pattern) -> bool {
    use can::Pattern_::*;
    match &pattern.value {
        Anything | Unit | Chr(_) | Str(_) | Int(_) => true,
        Var(_) | Record(_) | Alias(..) => false,
        Tuple(first, second, rest) => names_nothing(first) && names_nothing(second) && rest.iter().all(names_nothing),
        Ctor(_, _, _, args) | List(args) => args.iter().all(names_nothing),
        Cons(head, tail) => names_nothing(head) && names_nothing(tail),
    }
}

/// `let ( a, b ) = value`, where `value` is a pair being made (behind,
/// perhaps, names for things that are at hand): whether it can be a `let`
/// for each of the two, and no pair made.
fn apart(pattern: &can::Pattern, value: &TypedExpr) -> bool {
    let can::Pattern_::Tuple(_, _, rest) = &pattern.value else { return false };
    let mut end = value;
    loop {
        match &end.kind {
            TypedKind::Let(decls, body) => {
                let aliases = decls.iter().all(|decl| match decl {
                    TypedLetDecl::Def { params, body, .. } => {
                        params.is_empty()
                            && matches!(
                                body.kind,
                                TypedKind::Local(_) | TypedKind::Int(_) | TypedKind::Float(_) | TypedKind::Chr(_)
                            )
                    }
                    _ => false,
                });
                if !aliases || decls.len() != 1 {
                    return false;
                }
                end = body;
            }
            TypedKind::Tuple(_, _, third) => return rest.len() == third.iter().count(),
            _ => return false,
        }
    }
}

impl Pass<'_> {
    /// The `let`s for the parts of `pattern`, which `apart` has said yes to.
    fn part(&mut self, pattern: can::Pattern, value: TypedExpr, out: &mut Vec<TypedLetDecl>) {
        if !apart(&pattern, &value) {
            match pattern.value {
                can::Pattern_::Var(name) => out.push(TypedLetDecl::Def { name, params: Vec::new(), body: value }),
                can::Pattern_::Anything if self.total(&value) => {}
                _ => out.push(TypedLetDecl::Destruct(pattern, value)),
            }
            return;
        }
        let can::Pattern_::Tuple(first, second, rest) = pattern.value else { unreachable!() };
        let mut names: Vec<(Name, TypedExpr)> = Vec::new();
        let mut end = value;
        let (a, b, c) = loop {
            match end.kind {
                TypedKind::Let(mut decls, body) => {
                    let Some(TypedLetDecl::Def { name, body: named, .. }) = decls.pop() else { unreachable!() };
                    names.push((name, named));
                    end = *body;
                }
                TypedKind::Tuple(a, b, c) => break (a, b, c),
                _ => unreachable!(),
            }
        };
        let patterns = [*first, *second].into_iter().chain(rest);
        let items = [*a, *b].into_iter().chain(c.map(|c| *c));
        for (pattern, item) in patterns.zip(items) {
            // Each part behind the names it reads, and those they read.
            let item = names.iter().rev().fold(item, |body, (name, named)| {
                if mentions(&body, name) {
                    let_in(name.clone(), named.clone(), body)
                } else {
                    body
                }
            });
            self.part(pattern, item, out);
        }
    }
}

fn mentions(expr: &TypedExpr, name: &Name) -> bool {
    if let TypedKind::Local(local) = &expr.kind {
        return local == name;
    }
    let mut found = false;
    each_child(expr, &mut |child| found = found || mentions(child, name));
    found
}

/// What an expression is made of, counted.
fn size(expr: &TypedExpr) -> usize {
    let mut total = 1;
    each_child(expr, &mut |child| total += size(child));
    total
}

fn each_child<'e>(expr: &'e TypedExpr, f: &mut dyn FnMut(&'e TypedExpr)) {
    use TypedKind::*;
    match &expr.kind {
        Int(_) | Float(_) | Str(_) | Chr(_) | Unit | Local(_) | Global(_) | Foreign(..) | Ctor(..) | Accessor(_) => {}
        List(items) => items.iter().for_each(f),
        Negate(of) | Access(of, _) | Lambda(_, of) => f(of),
        Binop(_, _, _, left, right) => {
            f(left);
            f(right);
        }
        Call(function, args) => {
            f(function);
            args.iter().for_each(f);
        }
        If(branches, otherwise) => {
            for (condition, then) in branches {
                f(condition);
                f(then);
            }
            f(otherwise);
        }
        Let(decls, body) => {
            for decl in decls {
                each_decl_child(decl, f);
            }
            f(body);
        }
        Case(scrutinee, branches) => {
            f(scrutinee);
            branches.iter().for_each(|(_, body)| f(body));
        }
        Update(record, fields) => {
            f(record);
            fields.iter().for_each(|(_, field)| f(field));
        }
        Record(fields) => fields.iter().for_each(|(_, field)| f(field)),
        Tuple(first, second, third) => {
            f(first);
            f(second);
            if let Some(third) = third {
                f(third);
            }
        }
    }
}

fn each_decl_child<'e>(decl: &'e TypedLetDecl, f: &mut dyn FnMut(&'e TypedExpr)) {
    match decl {
        TypedLetDecl::Def { body, .. } => f(body),
        TypedLetDecl::Destruct(_, value) => f(value),
        TypedLetDecl::Recursive(decls) => decls.iter().for_each(|decl| each_decl_child(decl, f)),
    }
}

/// `expr` with each expression it is made of put through `f`.
fn map_children(expr: TypedExpr, f: &mut dyn FnMut(TypedExpr) -> TypedExpr) -> TypedExpr {
    use TypedKind::*;
    fn boxed(of: Box<TypedExpr>, f: &mut dyn FnMut(TypedExpr) -> TypedExpr) -> Box<TypedExpr> {
        Box::new(f(*of))
    }
    fn mapped(decl: TypedLetDecl, f: &mut dyn FnMut(TypedExpr) -> TypedExpr) -> TypedLetDecl {
        match decl {
            TypedLetDecl::Def { name, params, body } => TypedLetDecl::Def { name, params, body: f(body) },
            TypedLetDecl::Destruct(pattern, value) => TypedLetDecl::Destruct(pattern, f(value)),
            TypedLetDecl::Recursive(decls) => {
                TypedLetDecl::Recursive(decls.into_iter().map(|inner| mapped(inner, f)).collect())
            }
        }
    }
    let TypedExpr { tipe, kind, region } = expr;
    let kind = match kind {
        Int(_) | Float(_) | Str(_) | Chr(_) | Unit | Local(_) | Global(_) | Foreign(..) | Ctor(..) | Accessor(_) => {
            kind
        }
        List(items) => List(items.into_iter().map(|item| f(item)).collect()),
        Negate(of) => Negate(boxed(of, f)),
        Access(of, field) => Access(boxed(of, f), field),
        Lambda(params, body) => Lambda(params, boxed(body, f)),
        Binop(op, home, name, left, right) => {
            let left = boxed(left, f);
            Binop(op, home, name, left, boxed(right, f))
        }
        Call(function, args) => {
            let function = boxed(function, f);
            Call(function, args.into_iter().map(|arg| f(arg)).collect())
        }
        If(branches, otherwise) => {
            let branches = branches.into_iter().map(|(condition, then)| (f(condition), f(then))).collect();
            If(branches, boxed(otherwise, f))
        }
        Let(decls, body) => {
            let decls = decls.into_iter().map(|inner| mapped(inner, f)).collect();
            Let(decls, boxed(body, f))
        }
        Case(scrutinee, branches) => {
            let scrutinee = boxed(scrutinee, f);
            Case(scrutinee, branches.into_iter().map(|(pattern, body)| (pattern, f(body))).collect())
        }
        Update(record, fields) => {
            let record = boxed(record, f);
            Update(record, fields.into_iter().map(|(name, field)| (name, f(field))).collect())
        }
        Record(fields) => Record(fields.into_iter().map(|(name, field)| (name, f(field))).collect()),
        Tuple(first, second, third) => {
            let first = boxed(first, f);
            let second = boxed(second, f);
            Tuple(first, second, third.map(|third| boxed(third, f)))
        }
    };
    TypedExpr { tipe, kind, region }
}
