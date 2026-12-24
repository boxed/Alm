//! `Maybe.map`, `Result.andThen`, `Tuple.mapBoth` and their like as the
//! `case` each is, and a `case` on a `case` as one, on the canonical AST: for
//! the JavaScript backend, what `ir::combinators` is for the WasmGC one and
//! `lower::Lowerer::combinator` with `ir::fuse` for the native one.
//!
//! ```elm
//! half i |> Maybe.andThen half |> Maybe.map (\x -> x + 1) |> Maybe.withDefault 0
//! ```
//!
//! is three calls of the runtime's, each handed a function to call and each
//! but the last making a `Just` for the next to take apart. Written out and
//! joined, with `half` (a small function that makes what it gives) written
//! out where its result is taken apart, it is
//!
//! ```elm
//! if modBy 2 i == 0 then
//!     let a = i // 2 in
//!     if modBy 2 a == 0 then a // 2 + 1 else 0
//! else
//!     0
//! ```
//!
//! and nothing is made. The engine does much of this by itself for a small
//! function, and stops when the function that has the chain in it is large.
//!
//! Unlike the other two back ends, this one leaves a call alone when nothing
//! comes of writing it out but the `case`: `Maybe.map view model.item` is
//! shorter as the call, and a program's size counts here. A call is written
//! out when its result is taken apart where it stands (by a `case`, or by
//! another of these functions), when it is given a lambda, which is then
//! written where it is called, or when what it asks about is there to see.
//!
//! Every argument is still worked out, and in the order written: one that is
//! not there to see (a default that is a call, the second `Maybe` of a
//! `map2`) is named by a `let` in front of the `case`. The names made here
//! are `$c<n>`, which no Elm name is.
//!
//! Only functions of the module being compiled are written out where they
//! are called: a module's JavaScript is kept from one build to the next, and
//! depends on nothing of another module but its name.
//!
//! A function that is given some of its arguments, `adder 1`, and two
//! functions joined, `f >> g`, are each written as the one function they
//! are, `\x -> adder 1 x` and `\x -> g (f x)`, where it is known that
//! nothing happens until the last argument is there: the function is one of
//! the module's, a constructor, or one of the runtime's, and has more
//! parameters than it is given. The runtime makes such a function too, but
//! out of one made for every function of that many arguments, so that the
//! engine sees every one of them go through the same call. See `Callee`.
//!
//! `ALM_NO_CASE_FUSE` turns it off.

use std::collections::{HashMap, HashSet};

use crate::ast::canonical as can;
use crate::data::Name;
use crate::reporting::{Located, Region};

/// The most that writing a branch out more than once may add: what the
/// branch is made of, for each time after the first. (The other two back
/// ends allow this much for each time: there a program's size is not what it
/// is here, where it is sent to whoever runs it.)
const SMALL: usize = 16;

/// The most a function can be made of and still be written out where it is
/// called (see `Maker`).
const MAKER: usize = 40;

/// How many calls are written out in one function, at most.
const OPENED: usize = 64;

/// What is known of the module being compiled, from one definition to the
/// next: they come callees first (`can::Module::decls`).
#[derive(Default)]
pub(super) struct Fuse {
    /// How many parameters each function of the module has.
    arity: HashMap<Name, usize>,
    /// The functions that can be written out where they are called.
    makers: HashMap<Name, Maker>,
}

/// The parameters and the body of a definition, seeing through
/// `f = \a b -> …`.
fn parts(def: &can::Def) -> (&[can::Pattern], &can::Expr) {
    match &def.body.value {
        can::Expr_::Lambda(params, body) if def.args.is_empty() => (params, body),
        _ => (&def.args, &def.body),
    }
}

impl Fuse {
    pub(super) fn new(module: &can::Module) -> Fuse {
        let mut arity = HashMap::new();
        for group in &module.decls {
            let defs = match group {
                can::DeclGroup::Value(def) => std::slice::from_ref(def),
                can::DeclGroup::Recursive(defs) => defs.as_slice(),
            };
            for def in defs {
                arity.insert(def.name.value.clone(), parts(def).0.len());
            }
        }
        Fuse { arity, makers: HashMap::new() }
    }

    /// The definition as it is to be compiled, if that is not as it was
    /// written. `scalar` is the module's `scalar_comparisons`.
    pub(super) fn def(&mut self, def: &can::Def, scalar: &HashSet<Region>) -> Option<can::Def> {
        if !crate::ir::fuse::enabled() {
            return None;
        }
        let (params, body) = parts(def);
        let mut pass = Pass {
            counter: 0,
            arity: &self.arity,
            known: Vec::new(),
            makers: &self.makers,
            active: Vec::new(),
            opened: 0,
            scalar,
            partials: Vec::new(),
        };
        // A value is worked out once, where the module starts, and there a
        // `case` in the middle of an expression is not a statement. But one
        // that is a function short of arguments or two functions joined,
        // `increment = adder 1`, is the function it is, if nothing has to be
        // worked out to have it.
        if params.is_empty() {
            let function = match &body.value {
                can::Expr_::Binop(op, home, ..) => composes(op, home),
                can::Expr_::Call(function, args) => pass.alone(function, args.len()),
                _ => false,
            };
            if !function || shadows(params, body) {
                return None;
            }
            let mut lets = Vec::new();
            let callee = pass.callee(def.body.clone(), &mut lets);
            if !lets.is_empty() {
                return None;
            }
            let mut new = def.clone();
            new.body = pass.function(callee, def.body.region);
            return Some(new);
        }
        // Most definitions are done with here: nothing in them for the pass,
        // and not a maker either.
        let concerned = pass.concerns(body);
        if !concerned && !(makes(body) && within(body, MAKER)) {
            return None;
        }
        if shadows(params, body) {
            return None;
        }
        let mut changed = None;
        if concerned {
            let mut new = def.clone();
            let body = match &mut new.body.value {
                can::Expr_::Lambda(_, body) if new.args.is_empty() => &mut **body,
                _ => &mut new.body,
            };
            *body = pass.expr(take(body), false);
            changed = Some(new);
        }
        let (params, body) = parts(changed.as_ref().unwrap_or(def));
        let maker = Maker::of(&def.name.value, params, body).map(|mut maker| {
            maker.total = pass.total(body);
            maker
        });
        if let Some(maker) = maker {
            self.makers.insert(def.name.value.clone(), maker);
        }
        changed
    }
}

fn at(region: Region, value: can::Expr_) -> can::Expr {
    Located::new(region, value)
}

/// The expression, leaving something in its place.
fn take(expr: &mut can::Expr) -> can::Expr {
    std::mem::replace(expr, at(Region::ZERO, can::Expr_::Unit))
}

/// A small function that makes what it gives: `half x = if … then Just (x
/// // 2) else Nothing`, `pair i = ( i, i + 1 )`. Called where a `case` takes
/// the result apart, the call makes what the `case` reads once and drops.
/// There the function is written out in place of the call (`open`), and the
/// `case` meets the constructor being made, which is then not made.
///
/// It is written out nowhere else, and only if the `case` does go away for
/// it: this is no general inliner.
struct Maker {
    /// The parameters, those that have a name.
    params: Vec<Option<Name>>,
    /// The body, as this pass left it.
    body: can::Expr,
    /// Whether a call of it, with arguments that are there to be read, can
    /// do nothing but give a value (`Pass::total`).
    total: bool,
}

impl Maker {
    fn of(own: &Name, params: &[can::Pattern], body: &can::Expr) -> Option<Maker> {
        let params = params
            .iter()
            .map(|pattern| match &pattern.value {
                can::Pattern_::Var(name) => Some(Some(name.clone())),
                can::Pattern_::Anything => Some(None),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        let fit = makes(body) && within(body, MAKER) && plain(body, own);
        fit.then(|| Maker { params, body: body.clone(), total: false })
    }
}

/// Whether a value is a constructor or a tuple being made.
fn made(value: &can::Expr) -> bool {
    let counts = |ctor: &can::Ctor| !matches!(ctor.name.as_str(), "True" | "False");
    match &value.value {
        can::Expr_::Tuple(..) => true,
        can::Expr_::Call(function, args) => {
            matches!(&function.value, can::Expr_::VarCtor(_, _, ctor) if ctor.arity as usize == args.len() && counts(ctor))
        }
        can::Expr_::VarCtor(_, _, ctor) => ctor.arity == 0 && counts(ctor),
        _ => false,
    }
}

/// Whether an expression gives, one way through it at least, something it
/// makes there.
fn makes(expr: &can::Expr) -> bool {
    match &expr.value {
        can::Expr_::Let(_, body) => makes(body),
        can::Expr_::If(branches, otherwise) => branches.iter().any(|(_, then)| makes(then)) || makes(otherwise),
        can::Expr_::Case(_, branches) => branches.iter().any(|(_, body)| makes(body)),
        _ => made(expr),
    }
}

/// Whether a body can be written out where its function is called: it does
/// not mention the function, and every name it gives can be given another
/// (`freshen`).
fn plain(expr: &can::Expr, own: &Name) -> bool {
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
    let here = match &expr.value {
        can::Expr_::Lambda(..) | can::Expr_::Shader(_) => false,
        can::Expr_::VarTopLevel(name) => name != own,
        can::Expr_::Case(_, branches) => branches.iter().all(|(pattern, _)| renamable(pattern)),
        can::Expr_::Let(decls, _) => decls.iter().all(|decl| match decl {
            can::LetDecl::Def(def) => def.args.is_empty(),
            can::LetDecl::Destruct(pattern, _) => renamable(pattern),
            can::LetDecl::Recursive(_) => false,
        }),
        _ => true,
    };
    let mut all = here;
    each_child(expr, &mut |child| all = all && plain(child, own));
    all
}

/// The names a pattern gives.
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
fn shadows(params: &[can::Pattern], body: &can::Expr) -> bool {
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
    fn of(patterns: &[can::Pattern]) -> Vec<Name> {
        let mut out = Vec::new();
        patterns.iter().for_each(|pattern| names(pattern, &mut out));
        out
    }
    fn decl_names(decl: &can::LetDecl, out: &mut Vec<Name>) {
        match decl {
            can::LetDecl::Def(def) => out.push(def.name.value.clone()),
            can::LetDecl::Destruct(pattern, _) => names(pattern, out),
            can::LetDecl::Recursive(defs) => out.extend(defs.iter().map(|def| def.name.value.clone())),
        }
    }
    fn in_def(def: &can::Def, scope: &mut Vec<Name>) -> bool {
        let mark = scope.len();
        let found = given(of(&def.args), scope) || walk(&def.body, scope);
        scope.truncate(mark);
        found
    }
    fn walk(expr: &can::Expr, scope: &mut Vec<Name>) -> bool {
        let mark = scope.len();
        let found = match &expr.value {
            can::Expr_::Lambda(params, body) => given(of(params), scope) || walk(body, scope),
            can::Expr_::Case(scrutinee, branches) => {
                walk(scrutinee, scope)
                    || branches.iter().any(|(pattern, body)| {
                        let mark = scope.len();
                        let found = given(of(std::slice::from_ref(pattern)), scope) || walk(body, scope);
                        scope.truncate(mark);
                        found
                    })
            }
            can::Expr_::Let(decls, body) => {
                let mut new = Vec::new();
                decls.iter().for_each(|decl| decl_names(decl, &mut new));
                given(new, scope)
                    || decls.iter().any(|decl| match decl {
                        can::LetDecl::Def(def) => in_def(def, scope),
                        can::LetDecl::Destruct(_, value) => walk(value, scope),
                        can::LetDecl::Recursive(defs) => defs.iter().any(|def| in_def(def, scope)),
                    })
                    || walk(body, scope)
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
    given(of(params), &mut scope) || walk(body, &mut scope)
}

struct Pass<'a> {
    /// Numbers the names made here, within the definition.
    counter: usize,
    /// How many parameters each function of the module has.
    arity: &'a HashMap<Name, usize>,
    /// The locals a pattern has found to be of a constructor, in the
    /// branches being read: the name, and the constructor's index.
    known: Vec<(Name, u32)>,
    /// The functions that can be written out where they are called.
    makers: &'a HashMap<Name, Maker>,
    /// The ones being written out, which are not written out again inside
    /// themselves.
    active: Vec<Name>,
    /// How many have been, in this definition.
    opened: usize,
    /// The comparisons of the module that are of numbers, strings, characters
    /// or booleans (`can::Module::scalar_comparisons`), which cannot crash.
    scalar: &'a HashSet<Region>,
    /// The locals in scope that a `let` gave a function short of arguments:
    /// the name, the function, the arguments it has (each there to be read
    /// again), and how many it is short of.
    partials: Vec<(Name, can::Expr, Vec<can::Expr>, usize)>,
}

/// A function value, as what a call of it is.
///
/// `adder 1 >> scaleThenAdd 2 5` called with `x` is `scaleThenAdd 2 5 (adder
/// 1 x)`: two calls that name what they call, where the value was two
/// functions the runtime made, handed to a third, each calling the next
/// through a call that every function of the program goes through.
#[derive(Clone)]
enum Callee {
    /// A function that does nothing until it has `left` arguments more than
    /// `args`, which are there to be read whenever.
    Partial { function: can::Expr, args: Vec<can::Expr>, left: usize },
    /// A lambda: its body is written where it is called.
    Lambda(Vec<can::Pattern>, can::Expr),
    /// The first, and then the second on what it gives.
    Composed(Box<Callee>, Box<Callee>),
    /// `.name`
    Field(Name),
    /// Any other function, there to be read.
    Value(can::Expr),
}

/// `>>` or `<<`.
fn composes(op: &Name, home: &Name) -> bool {
    matches!(op.as_str(), ">>" | "<<") && home.as_str() == "Basics"
}

/// How many arguments a function of the runtime's takes, if it takes more
/// than one: `var $List$map = F2(` there says two.
fn kernel_arity(module: &Name, name: &Name) -> Option<usize> {
    static TABLE: std::sync::OnceLock<HashMap<String, usize>> = std::sync::OnceLock::new();
    let table = TABLE.get_or_init(|| {
        super::RUNTIME
            .lines()
            .filter_map(super::curried_def)
            .map(|(name, arity)| (name.to_string(), arity as usize))
            .collect()
    });
    table.get(&super::foreign(module, name)).copied()
}

/// Whether reading `value` again, and later, is the same as reading it once
/// where it is written. (A lambda is not: it is a function made each time.)
fn atom(value: &can::Expr) -> bool {
    use can::Expr_::*;
    match &value.value {
        Int(_) | Float(_) | Str(_) | Chr(_) | Unit | VarLocal(_) | VarTopLevel(_) | VarForeign(..) | VarCtor(..) => true,
        Access(record, _) => atom(record),
        _ => false,
    }
}

/// The `case` being moved inwards: its branches, and where it was written.
struct Outer<'a> {
    branches: &'a [(can::Pattern, can::Expr)],
    region: Region,
}

/// What is to be seen of a value where a `case` asks about it.
enum Shape<'a> {
    /// A constructor being called with all its arguments.
    Made(u32, &'a [can::Expr]),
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
    binds: Vec<(Option<Name>, can::Expr)>,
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

fn local(name: &Name, region: Region) -> can::Expr {
    at(region, can::Expr_::VarLocal(name.clone()))
}

/// A value made by a constructor of `Maybe` or `Result`.
fn make(union: &str, which: usize, args: Vec<can::Expr>, region: Region) -> can::Expr {
    let head = at(region, can::Expr_::VarCtor(union.into(), union.into(), ctor(union, which)));
    if args.is_empty() {
        head
    } else {
        at(region, can::Expr_::Call(Box::new(head), args))
    }
}

fn pair(first: can::Expr, second: can::Expr, region: Region) -> can::Expr {
    at(region, can::Expr_::Tuple(Box::new(first), Box::new(second), Vec::new()))
}

fn pair_pattern(first: can::Pattern, second: can::Pattern, region: Region) -> can::Pattern {
    Located::new(region, can::Pattern_::Tuple(Box::new(first), Box::new(second), Vec::new()))
}

fn def(name: Name, body: can::Expr) -> can::LetDecl {
    let name = Located::new(body.region, name);
    can::LetDecl::Def(can::Def { name, args: Vec::new(), body, annotation: None })
}

fn let_in(name: Name, value: can::Expr, body: can::Expr) -> can::Expr {
    let region = body.region;
    at(region, can::Expr_::Let(vec![def(name, value)], Box::new(body)))
}

/// `body` after `lets`, each in the scope of those before it.
fn wrap(lets: Vec<(Name, can::Expr)>, body: can::Expr) -> can::Expr {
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

/// Of the arguments of one of those functions: which are the functions it
/// calls, and where the values it takes apart start.
fn roles(module: &str, name: &str, n: usize) -> (std::ops::Range<usize>, usize) {
    match (module, name) {
        ("Tuple", "pair") => (0..0, n),
        ("Tuple", "mapBoth") => (0..2, 2),
        (_, "withDefault" | "fromMaybe" | "toMaybe" | "first" | "second") => (0..0, n - 1),
        (_, "map" | "andThen" | "mapError" | "mapFirst" | "mapSecond") => (0..1, 1),
        // map2 to map5
        _ => (0..1, 1),
    }
}

/// The combinator called by `function`, if it is one given all `n` of its
/// arguments.
fn combinator(function: &can::Expr, n: usize) -> Option<(&str, &str)> {
    let can::Expr_::VarForeign(module, name) = &function.value else { return None };
    (combinator_arity(module.as_str(), name.as_str()) == Some(n)).then(|| (module.as_str(), name.as_str()))
}

impl Pass<'_> {
    fn fresh(&mut self) -> Name {
        self.counter += 1;
        Name::from(format!("$c{}", self.counter))
    }

    /// Whether there is anything in `expr` for this pass: a call of one of
    /// the functions it writes out, or a `case` on something that is made
    /// there.
    fn concerns(&self, expr: &can::Expr) -> bool {
        let here = match &expr.value {
            can::Expr_::Call(function, args) => {
                combinator(function, args.len()).is_some()
                    || matches!(&function.value, can::Expr_::VarTopLevel(name) if self.makers.contains_key(name))
                    || matches!(&function.value, can::Expr_::Lambda(params, _) if params.len() == args.len())
                    || self.alone(function, args.len())
            }
            // (A `let` that names a function short of arguments is there
            // for its calls, which are then calls of the function.)
            can::Expr_::Let(decls, _)
                if decls.iter().any(|decl| matches!(decl, can::LetDecl::Def(def)
                    if def.args.is_empty() && matches!(&def.body.value, can::Expr_::Call(function, args)
                        if self.left(function, args.len()).is_some()))) =>
            {
                true
            }
            can::Expr_::Binop(op, home, ..) => composes(op, home),
            // One whose subject has something to see in it, or to move into.
            can::Expr_::Case(scrutinee, _) => {
                made(scrutinee)
                    || matches!(
                        scrutinee.value,
                        can::Expr_::Case(..) | can::Expr_::If(..) | can::Expr_::Let(..)
                    )
            }
            can::Expr_::Let(decls, _) => decls.iter().any(|decl| {
                matches!(decl, can::LetDecl::Destruct(pattern, value)
                    if matches!(pattern.value, can::Pattern_::Tuple(..)) && made(value))
            }),
            _ => false,
        };
        let mut found = here;
        each_child(expr, &mut |child| found = found || self.concerns(child));
        found
    }

    /// `expr` as it is to be compiled. `taken` says its value is taken apart
    /// where it stands, by a `case` or by one of the functions written as
    /// one.
    fn expr(&mut self, expr: can::Expr, taken: bool) -> can::Expr {
        let Located { region, value } = expr;
        match value {
            can::Expr_::Case(scrutinee, branches) => {
                let scrutinee = self.expr(*scrutinee, true);
                let branches = branches
                    .into_iter()
                    .map(|(pattern, body)| {
                        let before = self.known.len();
                        self.learn(&pattern);
                        let body = self.expr(body, taken);
                        self.known.truncate(before);
                        (pattern, body)
                    })
                    .collect();
                self.case(scrutinee, branches, region)
            }
            can::Expr_::Binop(op, home, name, left, right) if composes(&op, &home) => {
                let mut lets = Vec::new();
                let callee = self.callee(at(region, can::Expr_::Binop(op, home, name, left, right)), &mut lets);
                let function = self.function(callee, region);
                wrap(lets, function)
            }
            can::Expr_::Call(function, args) => {
                if let Some((module, name)) = combinator(&function, args.len()) {
                    let (module, name) = (module.to_string(), name.to_string());
                    return self.call(&module, &name, *function, args, region, taken);
                }
                // Short of arguments, and nothing happens until it has them.
                if self.alone(&function, args.len()) {
                    let mut lets = Vec::new();
                    let callee = self.callee(at(region, can::Expr_::Call(function, args)), &mut lets);
                    let function = self.function(callee, region);
                    return wrap(lets, function);
                }
                // A local that is such a function, given the rest.
                if let can::Expr_::VarLocal(name) = &function.value {
                    let found = self.partials.iter().rev().find(|(local, ..)| local == name);
                    if let Some((_, function, given, left)) = found.cloned() {
                        if args.len() == left {
                            let mut all = given;
                            all.extend(args.into_iter().map(|arg| self.expr(arg, false)));
                            return saturated(function, all, region);
                        }
                    }
                }
                // `(\( a, b ) -> …) value`, as `value |> (\( a, b ) -> …)` is
                // by now: a `let` for each parameter, and no function.
                if let can::Expr_::Lambda(params, _) = &function.value {
                    if params.len() == args.len() {
                        let can::Expr_::Lambda(params, body) = function.value else { unreachable!() };
                        // A record's constructor given every field is the
                        // record: the fields are in the order of the
                        // arguments, which is the order they are worked out in.
                        if super::record_ctor_fields(&params, &body).is_some() {
                            let can::Expr_::Record(fields) = body.value else { unreachable!() };
                            let fields = fields
                                .into_iter()
                                .zip(args)
                                .map(|((name, _), arg)| (name, self.expr(arg, false)))
                                .collect();
                            return at(region, can::Expr_::Record(fields));
                        }
                        let mut decls = Vec::with_capacity(params.len());
                        for (param, arg) in params.into_iter().zip(args) {
                            self.decl(can::LetDecl::Destruct(param, arg), &mut decls);
                        }
                        let body = self.expr(*body, taken);
                        return at(region, can::Expr_::Let(decls, Box::new(body)));
                    }
                }
                let function = self.expr(*function, false);
                let args = args.into_iter().map(|arg| self.expr(arg, false)).collect();
                at(region, can::Expr_::Call(Box::new(function), args))
            }
            can::Expr_::Let(decls, body) => {
                let before = self.partials.len();
                let mut split = Vec::with_capacity(decls.len());
                for decl in decls {
                    self.decl(decl, &mut split);
                }
                let body = self.expr(*body, taken);
                // A function short of arguments that was only ever called
                // with the rest: each call was written as the call it is, and
                // the function is not made.
                for (name, ..) in self.partials.drain(before..).rev() {
                    let own = |decl: &can::LetDecl| matches!(decl, can::LetDecl::Def(def) if def.name.value == name);
                    let used = mentions(&body, &name)
                        || split.iter().any(|decl| !own(decl) && decl_mentions(decl, &name));
                    if !used {
                        split.retain(|decl| !own(decl));
                    }
                }
                if split.is_empty() {
                    return body;
                }
                at(region, can::Expr_::Let(split, Box::new(body)))
            }
            can::Expr_::If(branches, otherwise) => {
                let branches = branches
                    .into_iter()
                    .map(|(condition, then)| (self.expr(condition, false), self.expr(then, taken)))
                    .collect();
                let otherwise = self.expr(*otherwise, taken);
                at(region, can::Expr_::If(branches, Box::new(otherwise)))
            }
            value => {
                let mut expr = at(region, value);
                for child in children_mut(&mut expr) {
                    *child = self.expr(take(child), false);
                }
                expr
            }
        }
    }

    fn in_def(&mut self, mut def: can::Def) -> can::Def {
        def.body = self.expr(def.body, false);
        def
    }

    fn decl(&mut self, decl: can::LetDecl, out: &mut Vec<can::LetDecl>) {
        match decl {
            // `step = twice f`: `step x` is then `twice f x`.
            can::LetDecl::Def(mut def)
                if def.args.is_empty()
                    && matches!(&def.body.value, can::Expr_::Call(function, args)
                        if self.short(function, args.len()).is_some()) =>
            {
                let region = def.body.region;
                let mut lets = Vec::new();
                let callee = self.callee(take(&mut def.body), &mut lets);
                out.extend(lets.into_iter().map(|(name, value)| self::def(name, value)));
                if let Callee::Partial { function, args, left } = &callee {
                    self.partials.push((def.name.value.clone(), function.clone(), args.clone(), *left));
                }
                def.body = self.function(callee, region);
                out.push(can::LetDecl::Def(def));
            }
            can::LetDecl::Def(def) => out.push(can::LetDecl::Def(self.in_def(def))),
            can::LetDecl::Recursive(defs) => {
                out.push(can::LetDecl::Recursive(defs.into_iter().map(|def| self.in_def(def)).collect()))
            }
            can::LetDecl::Destruct(pattern, value) => {
                let pulled = matches!(pattern.value, can::Pattern_::Tuple(..));
                let value = self.expr(value, pulled);
                // `( a, b ) = pair i`, where `pair` makes the pair: its body
                // here, the names it gives beside this one, and no pair.
                if let (true, can::Expr_::Call(function, args)) = (pulled, &value.value) {
                    if let Some(name) = self.maker(function, args) {
                        let (lets, mut body) = self.inline(&name, args.clone());
                        let mut inner = Vec::new();
                        while let can::Expr_::Let(decls, rest) = body.value {
                            inner.extend(decls);
                            body = *rest;
                        }
                        if apart(&pattern, &body) {
                            out.extend(lets.into_iter().map(|(name, body)| def(name, body)));
                            out.extend(inner);
                            self.part(pattern, body, out);
                            return;
                        }
                    }
                }
                if apart(&pattern, &value) {
                    self.part(pattern, value, out);
                } else {
                    match pattern.value {
                        can::Pattern_::Var(name) => out.push(def(name, value)),
                        _ => out.push(can::LetDecl::Destruct(pattern, value)),
                    }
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

    // FUNCTIONS SHORT OF ARGUMENTS, AND JOINED

    /// How many arguments more `function` takes than the `given` it is
    /// called with, if it is known to take more and to do nothing until it
    /// has them: a function of the module's, a constructor, or one of the
    /// runtime's.
    fn left(&self, function: &can::Expr, given: usize) -> Option<usize> {
        let arity = match &function.value {
            can::Expr_::VarTopLevel(name) => *self.arity.get(name)?,
            can::Expr_::VarCtor(_, _, ctor) => ctor.arity as usize,
            can::Expr_::VarForeign(module, name) => kernel_arity(module, name)?,
            _ => return None,
        };
        (given > 0 && arity > given).then(|| arity - given)
    }

    /// As `left`, and also for a local that a `let` gave such a function.
    fn short(&self, function: &can::Expr, given: usize) -> Option<usize> {
        if let can::Expr_::VarLocal(name) = &function.value {
            let (.., left) = self.partials.iter().rev().find(|(local, ..)| local == name)?;
            return (*left > given).then(|| *left - given);
        }
        self.left(function, given)
    }

    /// Whether a call short of arguments, standing on its own, is better
    /// written as the function it is. Not a function of two given one, `adder
    /// 1`: called as it is it gives a function that calls `adder` with both,
    /// which is all that could be written here, and longer (written out by
    /// hand it ran no faster). An operator is the exception: `(+) 3` is
    /// `\x -> 3 + x`, with no call in it.
    fn alone(&self, function: &can::Expr, given: usize) -> bool {
        let operator = matches!(&function.value, can::Expr_::VarForeign(module, name)
            if module.as_str() == "Basics" && matches!(name.as_str(), "add" | "sub" | "mul"));
        match self.short(function, given) {
            Some(1) if given == 1 && !operator => matches!(function.value, can::Expr_::VarLocal(_)),
            Some(_) => true,
            None => false,
        }
    }

    /// `value` there to be read whenever: itself, or a local that one of
    /// `lets` names it by.
    fn atomic(&mut self, value: can::Expr, lets: &mut Vec<(Name, can::Expr)>) -> can::Expr {
        if atom(&value) {
            return value;
        }
        let name = self.fresh();
        let named = local(&name, value.region);
        lets.push((name, value));
        named
    }

    /// The function value `f` as what a call of it is. What has to be worked
    /// out to have the function (an argument it already has, a function that
    /// a call gives) is worked out once, in the order written: `lets`.
    fn callee(&mut self, f: can::Expr, lets: &mut Vec<(Name, can::Expr)>) -> Callee {
        let Located { region, value } = f;
        match value {
            can::Expr_::Lambda(params, body) => {
                let body = self.expr(*body, false);
                Callee::Lambda(params, body)
            }
            can::Expr_::Binop(op, home, _, left, right) if composes(&op, &home) => {
                let left = self.callee(*left, lets);
                let right = self.callee(*right, lets);
                match op.as_str() {
                    ">>" => Callee::Composed(Box::new(left), Box::new(right)),
                    _ => Callee::Composed(Box::new(right), Box::new(left)),
                }
            }
            can::Expr_::Accessor(field) => Callee::Field(field),
            can::Expr_::Call(function, args) if self.short(&function, args.len()).is_some() => {
                let left = self.short(&function, args.len()).unwrap();
                let (function, mut all) = match &function.value {
                    can::Expr_::VarLocal(name) => {
                        let found = self.partials.iter().rev().find(|(local, ..)| local == name);
                        match found {
                            Some((_, function, given, _)) => (function.clone(), given.clone()),
                            None => unreachable!("`short` found it"),
                        }
                    }
                    _ => (*function, Vec::new()),
                };
                for arg in args {
                    let arg = self.expr(arg, false);
                    all.push(self.atomic(arg, lets));
                }
                Callee::Partial { function, args: all, left }
            }
            value => {
                let function = self.expr(at(region, value), false);
                Callee::Value(self.atomic(function, lets))
            }
        }
    }

    /// The call of `callee` with `arg`, which is written once in it.
    fn apply(&mut self, callee: Callee, arg: can::Expr, region: Region) -> can::Expr {
        match callee {
            Callee::Partial { function, mut args, left } => {
                args.push(arg);
                self.function(Callee::Partial { function, args, left: left - 1 }, region)
            }
            Callee::Lambda(mut params, body) => {
                let first = params.remove(0);
                let mut body = match params.is_empty() {
                    true => body,
                    false => at(region, can::Expr_::Lambda(params, Box::new(body))),
                };
                match (first.value, &arg.value) {
                    // (No name is given twice in a function this pass reads.)
                    (can::Pattern_::Var(name), can::Expr_::VarLocal(given)) => {
                        rename(&mut body, &name, given);
                        body
                    }
                    (can::Pattern_::Var(name), _) => let_in(name, arg, body),
                    (pattern, _) => {
                        let first = Located::new(first.region, pattern);
                        at(region, can::Expr_::Let(vec![can::LetDecl::Destruct(first, arg)], Box::new(body)))
                    }
                }
            }
            Callee::Composed(first, then) => {
                let inner = self.apply(*first, arg, region);
                self.apply(*then, inner, region)
            }
            Callee::Field(field) => at(region, can::Expr_::Access(Box::new(arg), Located::new(region, field))),
            Callee::Value(function) => at(region, can::Expr_::Call(Box::new(function), vec![arg])),
        }
    }

    /// `callee` as a function value: one function, that calls by name.
    fn function(&mut self, callee: Callee, region: Region) -> can::Expr {
        match callee {
            Callee::Partial { function, args, left: 0 } => saturated(function, args, region),
            Callee::Partial { function, mut args, left } => {
                let names: Vec<Name> = (0..left).map(|_| self.fresh()).collect();
                args.extend(names.iter().map(|name| local(name, region)));
                let params = names.iter().map(|name| var(name, region)).collect();
                at(region, can::Expr_::Lambda(params, Box::new(saturated(function, args, region))))
            }
            Callee::Lambda(params, body) => at(region, can::Expr_::Lambda(params, Box::new(body))),
            Callee::Composed(..) => {
                let name = self.fresh();
                let body = self.apply(callee, local(&name, region), region);
                at(region, can::Expr_::Lambda(vec![var(&name, region)], Box::new(body)))
            }
            Callee::Field(field) => at(region, can::Expr_::Accessor(field)),
            Callee::Value(function) => function,
        }
    }

    // COMBINATORS

    /// A call of `module.name` with all its arguments: the `case` it is, if
    /// something comes of writing it out, and the call if not.
    fn call(
        &mut self,
        module: &str,
        name: &str,
        function: can::Expr,
        args: Vec<can::Expr>,
        region: Region,
        taken: bool,
    ) -> can::Expr {
        let (functions, subjects) = roles(module, name, args.len());
        // A lambda to be written where it is called, with a parameter for
        // each value it is called with. (One that is written there: `adder 1`
        // is a lambda by the time it is looked at below, and by itself no
        // reason to write the call out.)
        let wanted = match (module, name) {
            ("Tuple", _) => 1,
            _ => args.len() - subjects,
        };
        let lambda = args[functions.clone()]
            .iter()
            .any(|f| matches!(&f.value, can::Expr_::Lambda(params, _) if params.len() == wanted));
        let args: Vec<can::Expr> =
            args.into_iter().enumerate().map(|(i, arg)| self.expr(arg, i >= subjects)).collect();
        let seen = args[subjects..].iter().any(|subject| self.visible(subject));
        if taken || lambda || seen || (module, name) == ("Tuple", "pair") {
            self.combinator(module, name, args, region)
        } else {
            at(region, can::Expr_::Call(Box::new(function), args))
        }
    }

    /// Whether a `case` on `subject` would find, somewhere, what it asks
    /// about: a constructor or a pair being made, or a call that `open`
    /// writes out.
    fn visible(&self, subject: &can::Expr) -> bool {
        match &subject.value {
            can::Expr_::Let(_, body) => self.visible(body),
            can::Expr_::If(branches, otherwise) => {
                branches.iter().any(|(_, then)| self.visible(then)) || self.visible(otherwise)
            }
            can::Expr_::Case(_, branches) => branches.iter().any(|(_, body)| self.visible(body)),
            can::Expr_::Call(function, args) if self.maker(function, args).is_some() => true,
            can::Expr_::Tuple(..) => true,
            _ => self.shape(subject).is_some(),
        }
    }

    /// The call of `module.name` with `args`, as the `case` it is.
    fn combinator(&mut self, module: &str, name: &str, mut args: Vec<can::Expr>, region: Region) -> can::Expr {
        let union = module;
        let mut lets: Vec<(Name, can::Expr)> = Vec::new();
        let body = match (module, name) {
            (_, "withDefault") => {
                let subject = args.pop().unwrap();
                let default = args.pop().unwrap();
                let default = self.named(default, &mut lets);
                let held = self.fresh();
                let branches = vec![
                    (ctor_pattern(union, 0, vec![var(&held, region)], region), local(&held, region)),
                    (any_of(union, 1, region), default),
                ];
                self.case(subject, branches, region)
            }
            (MAYBE | RESULT, "map" | "andThen") => {
                let subject = args.pop().unwrap();
                let f = args.pop().unwrap();
                let (patterns, body) = self.applied(f, 1, &mut lets, region);
                let body = if name == "map" { make(union, 0, vec![body], region) } else { body };
                let branches = vec![(ctor_pattern(union, 0, patterns, region), body), self.pass(union, 1, region)];
                self.case(subject, branches, region)
            }
            (RESULT, "mapError") => {
                let subject = args.pop().unwrap();
                let f = args.pop().unwrap();
                let (patterns, body) = self.applied(f, 1, &mut lets, region);
                let branches = vec![
                    self.pass(union, 0, region),
                    (ctor_pattern(union, 1, patterns, region), make(union, 1, vec![body], region)),
                ];
                self.case(subject, branches, region)
            }
            (RESULT, "toMaybe") => {
                let subject = args.pop().unwrap();
                let held = self.fresh();
                let branches = vec![
                    (
                        ctor_pattern(RESULT, 0, vec![var(&held, region)], region),
                        make(MAYBE, 0, vec![local(&held, region)], region),
                    ),
                    (any_of(RESULT, 1, region), make(MAYBE, 1, Vec::new(), region)),
                ];
                self.case(subject, branches, region)
            }
            (RESULT, "fromMaybe") => {
                let subject = args.pop().unwrap();
                let error = args.pop().unwrap();
                let error = self.named(error, &mut lets);
                let held = self.fresh();
                let branches = vec![
                    (
                        ctor_pattern(MAYBE, 0, vec![var(&held, region)], region),
                        make(RESULT, 0, vec![local(&held, region)], region),
                    ),
                    (any_of(MAYBE, 1, region), make(RESULT, 1, vec![error], region)),
                ];
                self.case(subject, branches, region)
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
                let mut inner = make(union, 0, vec![body], region);
                for (subject, pattern) in subjects.into_iter().zip(patterns).rev() {
                    let branches =
                        vec![(ctor_pattern(union, 0, vec![pattern], region), inner), self.pass(union, 1, region)];
                    inner = self.case(subject, branches, region);
                }
                inner
            }
            ("Tuple", "pair") => {
                let second = args.pop().unwrap();
                let first = args.pop().unwrap();
                pair(first, second, region)
            }
            ("Tuple", "first" | "second") => {
                let subject = args.pop().unwrap();
                let held = self.fresh();
                let any = Located::new(region, can::Pattern_::Anything);
                let (first, second) = if name == "first" { (var(&held, region), any) } else { (any, var(&held, region)) };
                let branches = vec![(pair_pattern(first, second, region), local(&held, region))];
                self.case(subject, branches, region)
            }
            ("Tuple", "mapFirst" | "mapSecond") => {
                let subject = args.pop().unwrap();
                let f = args.pop().unwrap();
                let (mut patterns, body) = self.applied(f, 1, &mut lets, region);
                let mapped = patterns.pop().unwrap();
                let kept = self.fresh();
                let (pattern, items) = if name == "mapFirst" {
                    ((mapped, var(&kept, region)), (body, local(&kept, region)))
                } else {
                    ((var(&kept, region), mapped), (local(&kept, region), body))
                };
                let branches = vec![(pair_pattern(pattern.0, pattern.1, region), pair(items.0, items.1, region))];
                self.case(subject, branches, region)
            }
            ("Tuple", _) => {
                // mapBoth
                let subject = args.pop().unwrap();
                let g = args.pop().unwrap();
                let f = args.pop().unwrap();
                let (mut first, first_body) = self.applied(f, 1, &mut lets, region);
                let (mut second, second_body) = self.applied(g, 1, &mut lets, region);
                let pattern = pair_pattern(first.pop().unwrap(), second.pop().unwrap(), region);
                self.case(subject, vec![(pattern, pair(first_body, second_body, region))], region)
            }
            _ => unreachable!("combinator_arity knows {module}.{name}"),
        };
        wrap(lets, body)
    }

    /// The branch for a constructor that a combinator hands on as it finds
    /// it: `Nothing -> Nothing`, and `(Err _) as r -> r`, which is the value
    /// that was there and not another like it.
    fn pass(&mut self, union: &str, which: usize, region: Region) -> (can::Pattern, can::Expr) {
        if union == MAYBE {
            return (any_of(MAYBE, which, region), make(MAYBE, which, Vec::new(), region));
        }
        let whole = self.fresh();
        let pattern = can::Pattern_::Alias(Box::new(any_of(union, which, region)), Located::new(region, whole.clone()));
        (Located::new(region, pattern), local(&whole, region))
    }

    /// `value` as something that can be written where it is wanted: itself
    /// when working it out is nothing, and otherwise a local that one of
    /// `lets` names it by.
    fn named(&mut self, value: can::Expr, lets: &mut Vec<(Name, can::Expr)>) -> can::Expr {
        if at_hand(&value) {
            return value;
        }
        let name = self.fresh();
        let named = local(&name, value.region);
        lets.push((name, value));
        named
    }

    /// Whether working `value` out can do nothing but give a value: not
    /// crash, and not go on for ever. An answer of no is always right.
    fn total(&self, value: &can::Expr) -> bool {
        use can::Expr_::*;
        match &value.value {
            Call(function, args) => {
                let known = match &function.value {
                    VarCtor(..) => true,
                    // By a number that is written there and is not 0.
                    VarForeign(module, name) => {
                        module.as_str() == "Basics"
                            && matches!(name.as_str(), "modBy" | "remainderBy")
                            && matches!(args.first().map(|by| &by.value), Some(Int(by)) if *by != 0)
                            && args.len() == 2
                    }
                    VarTopLevel(name) => {
                        self.makers.get(name).is_some_and(|maker| maker.total && maker.params.len() == args.len())
                    }
                    _ => false,
                };
                known && args.iter().all(|arg| self.total(arg))
            }
            If(branches, otherwise) => {
                branches.iter().all(|(condition, then)| self.total(condition) && self.total(then))
                    && self.total(otherwise)
            }
            Let(decls, body) => {
                decls.iter().all(|decl| match decl {
                    can::LetDecl::Def(def) => def.args.is_empty() && self.total(&def.body),
                    can::LetDecl::Destruct(pattern, value) => irrefutable(pattern) && self.total(value),
                    can::LetDecl::Recursive(_) => false,
                }) && self.total(body)
            }
            // (One of the branches is taken: the type checker saw to that.)
            Case(scrutinee, branches) => self.total(scrutinee) && branches.iter().all(|(_, body)| self.total(body)),
            Tuple(first, second, rest) => {
                self.total(first) && self.total(second) && rest.iter().all(|item| self.total(item))
            }
            Record(fields) => fields.iter().all(|(_, field)| self.total(field)),
            Access(record, _) => self.total(record),
            Negate(of) => self.total(of),
            Binop(op, _, _, left, right) => {
                let known = match op.as_str() {
                    // (Dividing by 0 gives 0.)
                    "+" | "-" | "*" | "//" | "/" | "&&" | "||" => true,
                    // Comparing crashes on a function, which none of these has.
                    "==" | "/=" | "<" | ">" | "<=" | ">=" => self.scalar.contains(&value.region),
                    _ => false,
                };
                known && self.total(left) && self.total(right)
            }
            _ => at_hand(value),
        }
    }

    /// The call of `f` with `n` arguments, as the body of a branch: the
    /// patterns that name the arguments there, and the call. A lambda is its
    /// own body, and its parameters the patterns.
    fn applied(
        &mut self,
        f: can::Expr,
        n: usize,
        lets: &mut Vec<(Name, can::Expr)>,
        region: Region,
    ) -> (Vec<can::Pattern>, can::Expr) {
        let f = match f {
            Located { value: can::Expr_::Lambda(params, body), .. } if params.len() == n => {
                return (params, *body);
            }
            other => other,
        };
        let names: Vec<Name> = (0..n).map(|_| self.fresh()).collect();
        let patterns = names.iter().map(|name| var(name, region)).collect();
        let mut args: Vec<can::Expr> = names.iter().map(|name| local(name, region)).collect();
        // `(+)` is the operator.
        if let (2, can::Expr_::VarForeign(module, name)) = (n, &f.value) {
            let op = match (module.as_str(), name.as_str()) {
                ("Basics", "add") => Some("+"),
                ("Basics", "sub") => Some("-"),
                ("Basics", "mul") => Some("*"),
                _ => None,
            };
            if let Some(op) = op {
                let right = Box::new(args.pop().unwrap());
                let left = Box::new(args.pop().unwrap());
                let value = can::Expr_::Binop(op.into(), module.clone(), name.clone(), left, right);
                return (patterns, at(region, value));
            }
        }
        // `.name` is the field.
        if let (1, can::Expr_::Accessor(field)) = (n, &f.value) {
            let record = Box::new(args.pop().unwrap());
            return (patterns, at(region, can::Expr_::Access(record, Located::new(region, field.clone()))));
        }
        let callee = match f {
            // `Maybe.andThen (parse options)`: the call `parse options x`,
            // where `parse` does nothing until it has them all.
            Located { value: can::Expr_::Call(function, given), region: was }
                if matches!(&function.value, can::Expr_::VarTopLevel(name)
                    if self.arity.get(name).is_some_and(|arity| *arity >= given.len() + n)) =>
            {
                let _ = was;
                let mut all: Vec<can::Expr> = given.into_iter().map(|arg| self.named(arg, lets)).collect();
                all.append(&mut args);
                return (patterns, at(region, can::Expr_::Call(function, all)));
            }
            other => self.named(other, lets),
        };
        (patterns, at(region, can::Expr_::Call(Box::new(callee), args)))
    }

    // A CASE ON A CASE

    fn shape<'e>(&self, value: &'e can::Expr) -> Option<Shape<'e>> {
        let made = |ctor: &can::Ctor| !matches!(ctor.name.as_str(), "True" | "False");
        match &value.value {
            can::Expr_::Call(function, args) => match &function.value {
                can::Expr_::VarCtor(_, _, ctor) if ctor.arity as usize == args.len() && made(ctor) => {
                    Some(Shape::Made(ctor.index, args))
                }
                _ => None,
            },
            can::Expr_::VarCtor(_, _, ctor) if ctor.arity == 0 && made(ctor) => Some(Shape::Made(ctor.index, &[])),
            can::Expr_::VarLocal(name) => {
                self.known.iter().rev().find(|(known, _)| known == name).map(|(_, index)| Shape::Tested(*index))
            }
            _ => None,
        }
    }

    /// A `case`, with its subject and its branches done already.
    fn case(&mut self, scrutinee: can::Expr, branches: Vec<(can::Pattern, can::Expr)>, region: Region) -> can::Expr {
        let outer = Outer { branches: &branches, region };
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
        at(region, can::Expr_::Case(Box::new(scrutinee), branches))
    }

    /// Whether the `case` is to move into `subject`: one of its branches is
    /// chosen somewhere there, and none that is not small is written twice.
    fn fits(&mut self, subject: &can::Expr, outer: &Outer) -> bool {
        let mut uses = vec![0usize; outer.branches.len()];
        let mut seen = 0;
        self.count(subject, outer, &mut uses, &mut seen);
        seen > 0 && outer.branches.iter().zip(&uses).all(|((_, body), &uses)| uses < 2 || within(body, SMALL / (uses - 1)))
    }

    // FUNCTIONS THAT MAKE WHAT THEY GIVE

    /// The function called, if the call is one to write out: a `Maker`
    /// given all its arguments.
    fn maker(&self, function: &can::Expr, args: &[can::Expr]) -> Option<Name> {
        let can::Expr_::VarTopLevel(name) = &function.value else { return None };
        let maker = self.makers.get(name)?;
        let free = self.opened < OPENED && !self.active.contains(name);
        (free && maker.params.len() == args.len()).then(|| name.clone())
    }

    /// Whether `subject` gets its value, somewhere, from a call `open`
    /// would write out.
    fn opens(&self, subject: &can::Expr) -> bool {
        match &subject.value {
            can::Expr_::Let(_, body) => self.opens(body),
            can::Expr_::If(branches, otherwise) => {
                branches.iter().any(|(_, then)| self.opens(then)) || self.opens(otherwise)
            }
            can::Expr_::Case(_, branches) => branches.iter().any(|(_, body)| self.opens(body)),
            can::Expr_::Call(function, args) => self.maker(function, args).is_some(),
            _ => false,
        }
    }

    /// `subject`, with the calls it gets its value from written out.
    fn open(&mut self, subject: can::Expr) -> can::Expr {
        let Located { region, value } = subject;
        let value = match value {
            can::Expr_::Let(decls, body) => can::Expr_::Let(decls, Box::new(self.open(*body))),
            can::Expr_::If(branches, otherwise) => can::Expr_::If(
                branches.into_iter().map(|(condition, then)| (condition, self.open(then))).collect(),
                Box::new(self.open(*otherwise)),
            ),
            can::Expr_::Case(scrutinee, branches) => can::Expr_::Case(
                scrutinee,
                branches.into_iter().map(|(pattern, body)| (pattern, self.open(body))).collect(),
            ),
            can::Expr_::Call(function, args) => match self.maker(&function, &args) {
                Some(name) => {
                    let (lets, body) = self.inline(&name, args);
                    self.active.push(name);
                    let body = self.open(body);
                    self.active.pop();
                    return wrap(lets, body);
                }
                None => can::Expr_::Call(function, args),
            },
            value => value,
        };
        at(region, value)
    }

    /// The body of the maker `name` for these arguments, and in front of it
    /// the names for the arguments that need one: an argument that is a
    /// local is read where the parameter was. Every name the body gives is
    /// a new one, so nothing of the function it is written into is hidden
    /// by it, and nothing in it by what is moved into it.
    fn inline(&mut self, name: &Name, args: Vec<can::Expr>) -> (Vec<(Name, can::Expr)>, can::Expr) {
        let makers = self.makers;
        let maker = &makers[name];
        self.opened += 1;
        let mut scope: Vec<(Name, Name)> = Vec::new();
        let mut lets = Vec::new();
        for (param, arg) in maker.params.iter().zip(args) {
            match (&arg.value, param) {
                (can::Expr_::VarLocal(local), Some(param)) => scope.push((param.clone(), local.clone())),
                (can::Expr_::VarLocal(_), None) => {}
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
    fn freshen(&mut self, expr: &mut can::Expr, scope: &mut Vec<(Name, Name)>) {
        match &mut expr.value {
            can::Expr_::VarLocal(name) => {
                if let Some((_, new)) = scope.iter().rev().find(|(old, _)| old == name) {
                    *name = new.clone();
                }
            }
            can::Expr_::Case(scrutinee, branches) => {
                self.freshen(scrutinee, scope);
                for (pattern, body) in branches {
                    let mark = scope.len();
                    self.freshen_pattern(pattern, scope);
                    self.freshen(body, scope);
                    scope.truncate(mark);
                }
            }
            can::Expr_::Let(decls, body) => {
                let mark = scope.len();
                for decl in decls.iter_mut() {
                    match decl {
                        can::LetDecl::Def(def) => {
                            let fresh = self.fresh();
                            scope.push((std::mem::replace(&mut def.name.value, fresh.clone()), fresh));
                        }
                        can::LetDecl::Destruct(pattern, _) => self.freshen_pattern(pattern, scope),
                        can::LetDecl::Recursive(_) => {}
                    }
                }
                for decl in decls.iter_mut() {
                    match decl {
                        can::LetDecl::Def(def) => self.freshen(&mut def.body, scope),
                        can::LetDecl::Destruct(_, value) => self.freshen(value, scope),
                        can::LetDecl::Recursive(_) => {}
                    }
                }
                self.freshen(body, scope);
                scope.truncate(mark);
            }
            _ => {
                for child in children_mut(expr) {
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
    fn count(&mut self, subject: &can::Expr, outer: &Outer, uses: &mut [usize], seen: &mut usize) {
        match &subject.value {
            can::Expr_::Let(_, body) => self.count(body, outer, uses, seen),
            can::Expr_::If(branches, otherwise) => {
                for (_, then) in branches {
                    self.count(then, outer, uses, seen);
                }
                self.count(otherwise, outer, uses, seen);
            }
            can::Expr_::Case(_, branches) => {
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
    fn push(&mut self, subject: can::Expr, outer: &Outer) -> can::Expr {
        let Located { region, value } = subject;
        let value = match value {
            can::Expr_::Let(decls, body) => can::Expr_::Let(decls, Box::new(self.push(*body, outer))),
            can::Expr_::If(branches, otherwise) => can::Expr_::If(
                branches.into_iter().map(|(condition, then)| (condition, self.push(then, outer))).collect(),
                Box::new(self.push(*otherwise, outer)),
            ),
            can::Expr_::Case(scrutinee, branches) => can::Expr_::Case(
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
            value => {
                let leaf = at(region, value);
                return match self.choose(&leaf, outer.branches) {
                    Some(chosen) => self.taken(leaf, chosen, outer),
                    None => at(outer.region, can::Expr_::Case(Box::new(leaf), outer.branches.to_vec())),
                };
            }
        };
        at(region, value)
    }

    /// Which of `branches` the value `leaf` takes, if that is to be seen.
    fn choose(&self, leaf: &can::Expr, branches: &[(can::Pattern, can::Expr)]) -> Option<Chosen> {
        use can::Expr_::*;
        let shape = self.shape(leaf);
        let plain = matches!(leaf.value, Tuple(..) | VarLocal(_) | Int(_) | Chr(_) | Str(_));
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
    fn matches(&self, pattern: &can::Pattern, value: &can::Expr, binds: &mut Vec<(Option<Name>, can::Expr)>) -> Answer {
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
            Tuple(first, second, rest) => match &value.value {
                can::Expr_::Tuple(a, b, c) if rest.len() == c.len() => {
                    let patterns = [&**first, &**second].into_iter().chain(rest.iter());
                    let items = [&**a, &**b].into_iter().chain(c.iter());
                    self.every(patterns.zip(items), binds)
                }
                _ => Answer::Unknown,
            },
            Int(wanted) => match &value.value {
                can::Expr_::Int(n) => yes(n == wanted),
                _ => Answer::Unknown,
            },
            Chr(wanted) => match &value.value {
                can::Expr_::Chr(c) => yes(c == wanted),
                _ => Answer::Unknown,
            },
            Str(wanted) => match &value.value {
                can::Expr_::Str(s) => yes(s == wanted),
                _ => Answer::Unknown,
            },
            Record(_) | List(_) | Cons(..) => Answer::Unknown,
        }
    }

    fn every<'e>(
        &self,
        pairs: impl Iterator<Item = (&'e can::Pattern, &'e can::Expr)>,
        binds: &mut Vec<(Option<Name>, can::Expr)>,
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
    fn taken(&mut self, leaf: can::Expr, chosen: Chosen, outer: &Outer) -> can::Expr {
        let (pattern, body) = &outer.branches[chosen.at];
        let mut body = body.clone();
        if chosen.narrow {
            return at(outer.region, can::Expr_::Case(Box::new(leaf), vec![(pattern.clone(), body)]));
        }
        // A name the pattern gives may be one a part of the value reads (the
        // two were written in different places, and are different things):
        // then every part is worked out first, under a name of its own.
        let given: Vec<&Name> = chosen.binds.iter().filter_map(|(name, _)| name.as_ref()).collect();
        let clash = chosen.binds.iter().any(|(_, value)| given.iter().any(|name| mentions(value, name)));
        let mut lets: Vec<(Option<Name>, can::Expr)> = Vec::new();
        if clash {
            let mut names = Vec::new();
            for (name, value) in chosen.binds {
                if name.is_none() && self.total(&value) {
                    continue;
                }
                let temp = self.fresh();
                if let Some(name) = name {
                    names.push((Some(name), local(&temp, value.region)));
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
                Some(name) if matches!(&body.value, can::Expr_::VarLocal(local) if *local == name) => value,
                // Another name for a local is that local. (Every name in the
                // function stands for one thing: `shadows`.)
                Some(name) if matches!(value.value, can::Expr_::VarLocal(_)) => {
                    let can::Expr_::VarLocal(to) = &value.value else { unreachable!() };
                    rename(&mut body, &name, to);
                    body
                }
                Some(name) => let_in(name, value, body),
                None => {
                    let region = body.region;
                    let decl = can::LetDecl::Destruct(Located::new(region, can::Pattern_::Anything), value);
                    at(region, can::Expr_::Let(vec![decl], Box::new(body)))
                }
            };
        }
        body
    }

    /// The `let`s for the parts of `pattern`, which `apart` has said yes to.
    fn part(&mut self, pattern: can::Pattern, value: can::Expr, out: &mut Vec<can::LetDecl>) {
        if !apart(&pattern, &value) {
            match pattern.value {
                can::Pattern_::Var(name) => out.push(def(name, value)),
                can::Pattern_::Anything if self.total(&value) => {}
                _ => out.push(can::LetDecl::Destruct(pattern, value)),
            }
            return;
        }
        let can::Pattern_::Tuple(first, second, rest) = pattern.value else { unreachable!() };
        let mut names: Vec<(Name, can::Expr)> = Vec::new();
        let mut end = value;
        let (a, b, c) = loop {
            match end.value {
                can::Expr_::Let(mut decls, body) => {
                    let Some(can::LetDecl::Def(named)) = decls.pop() else { unreachable!() };
                    names.push((named.name.value, named.body));
                    end = *body;
                }
                can::Expr_::Tuple(a, b, c) => break (a, b, c),
                _ => unreachable!(),
            }
        };
        let patterns = [*first, *second].into_iter().chain(rest);
        let items = [*a, *b].into_iter().chain(c);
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

/// Whether `value` is there without anything being worked out. (A value of
/// the top of a module is: JavaScript has worked those out before any
/// function is called.)
fn at_hand(value: &can::Expr) -> bool {
    use can::Expr_::*;
    match &value.value {
        Int(_) | Float(_) | Str(_) | Chr(_) | Unit | VarLocal(_) | VarTopLevel(_) | VarForeign(..) | VarCtor(..)
        | Accessor(_) | Lambda(..) => true,
        // A field of a record that is there.
        Access(record, _) => at_hand(record),
        _ => false,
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
    let mut out = Vec::new();
    names(pattern, &mut out);
    out.is_empty()
}

/// `let ( a, b ) = value`, where `value` is a pair being made (behind,
/// perhaps, names for things that are at hand): whether it can be a `let`
/// for each of the two, and no pair made.
fn apart(pattern: &can::Pattern, value: &can::Expr) -> bool {
    use can::Expr_::*;
    let can::Pattern_::Tuple(_, _, rest) = &pattern.value else { return false };
    let mut end = value;
    loop {
        match &end.value {
            Let(decls, body) => {
                let aliases = decls.iter().all(|decl| match decl {
                    can::LetDecl::Def(def) => {
                        def.args.is_empty() && matches!(def.body.value, VarLocal(_) | Int(_) | Float(_) | Chr(_))
                    }
                    _ => false,
                });
                if !aliases || decls.len() != 1 {
                    return false;
                }
                end = body;
            }
            Tuple(_, _, third) => return rest.len() == third.len(),
            _ => return false,
        }
    }
}

/// Reads `to` wherever `expr` reads `from`.
fn rename(expr: &mut can::Expr, from: &Name, to: &Name) {
    if let can::Expr_::VarLocal(local) = &mut expr.value {
        if local == from {
            *local = to.clone();
        }
        return;
    }
    for child in children_mut(expr) {
        rename(child, from, to);
    }
}

/// `function` called with all the arguments it takes. `(+)` is the operator.
fn saturated(function: can::Expr, mut args: Vec<can::Expr>, region: Region) -> can::Expr {
    if let (2, can::Expr_::VarForeign(module, name)) = (args.len(), &function.value) {
        let op = match (module.as_str(), name.as_str()) {
            ("Basics", "add") => Some("+"),
            ("Basics", "sub") => Some("-"),
            ("Basics", "mul") => Some("*"),
            _ => None,
        };
        if let Some(op) = op {
            let right = Box::new(args.pop().unwrap());
            let left = Box::new(args.pop().unwrap());
            return at(region, can::Expr_::Binop(op.into(), module.clone(), name.clone(), left, right));
        }
    }
    at(region, can::Expr_::Call(Box::new(function), args))
}

fn decl_mentions(decl: &can::LetDecl, name: &Name) -> bool {
    match decl {
        can::LetDecl::Def(def) => mentions(&def.body, name),
        can::LetDecl::Destruct(_, value) => mentions(value, name),
        can::LetDecl::Recursive(defs) => defs.iter().any(|def| mentions(&def.body, name)),
    }
}

fn mentions(expr: &can::Expr, name: &Name) -> bool {
    if let can::Expr_::VarLocal(local) = &expr.value {
        return local == name;
    }
    let mut found = false;
    each_child(expr, &mut |child| found = found || mentions(child, name));
    found
}

/// Whether an expression is made of no more than `most` expressions.
fn within(expr: &can::Expr, most: usize) -> bool {
    fn count(expr: &can::Expr, left: &mut usize) -> bool {
        if *left == 0 {
            return false;
        }
        *left -= 1;
        let mut fits = true;
        each_child(expr, &mut |child| fits = fits && count(child, left));
        fits
    }
    let mut left = most;
    count(expr, &mut left)
}

fn each_child<'e>(expr: &'e can::Expr, f: &mut dyn FnMut(&'e can::Expr)) {
    use can::Expr_::*;
    match &expr.value {
        VarLocal(_) | VarTopLevel(_) | VarForeign(..) | VarCtor(..) | Chr(_) | Str(_) | Int(_) | Float(_)
        | Accessor(_) | Unit | Shader(_) => {}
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
                match decl {
                    can::LetDecl::Def(def) => f(&def.body),
                    can::LetDecl::Destruct(_, value) => f(value),
                    can::LetDecl::Recursive(defs) => defs.iter().for_each(|def| f(&def.body)),
                }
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
        Tuple(first, second, rest) => {
            f(first);
            f(second);
            rest.iter().for_each(f);
        }
    }
}

/// The expressions `expr` is made of, in the order they are written.
fn children_mut(expr: &mut can::Expr) -> Vec<&mut can::Expr> {
    use can::Expr_::*;
    let mut out: Vec<&mut can::Expr> = Vec::new();
    match &mut expr.value {
        VarLocal(_) | VarTopLevel(_) | VarForeign(..) | VarCtor(..) | Chr(_) | Str(_) | Int(_) | Float(_)
        | Accessor(_) | Unit | Shader(_) => {}
        List(items) => out.extend(items.iter_mut()),
        Negate(of) | Access(of, _) | Lambda(_, of) => out.push(of),
        Binop(_, _, _, left, right) => {
            out.push(left);
            out.push(right);
        }
        Call(function, args) => {
            out.push(function);
            out.extend(args.iter_mut());
        }
        If(branches, otherwise) => {
            for (condition, then) in branches.iter_mut() {
                out.push(condition);
                out.push(then);
            }
            out.push(otherwise);
        }
        Let(decls, body) => {
            for decl in decls.iter_mut() {
                match decl {
                    can::LetDecl::Def(def) => out.push(&mut def.body),
                    can::LetDecl::Destruct(_, value) => out.push(value),
                    can::LetDecl::Recursive(defs) => out.extend(defs.iter_mut().map(|def| &mut def.body)),
                }
            }
            out.push(body);
        }
        Case(scrutinee, branches) => {
            out.push(scrutinee);
            out.extend(branches.iter_mut().map(|(_, body)| body));
        }
        Update(record, fields) => {
            out.push(record);
            out.extend(fields.iter_mut().map(|(_, field)| field));
        }
        Record(fields) => out.extend(fields.iter_mut().map(|(_, field)| field)),
        Tuple(first, second, rest) => {
            out.push(first);
            out.push(second);
            out.extend(rest.iter_mut());
        }
    }
    out
}
