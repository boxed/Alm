//! A `case` on what another `case` gives, on the lowered IR, for the native
//! backend.
//!
//! ```elm
//! half i |> Maybe.andThen half |> Maybe.map (\x -> x + 1) |> Maybe.withDefault 0
//! ```
//!
//! Lowering writes each of `Maybe.andThen`, `Maybe.map` and
//! `Maybe.withDefault` as the `case` it is (`lower::Lowerer::combinator`), so
//! the chain is a `case` whose subject is a `case` whose subject is a `case`,
//! and each stage but the last makes a `Just` for the next to take apart
//! again. Here the outer `case` moves into the inner one's branches, where
//! what it asks about is mostly there to see:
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
//! No `Just` is made but the ones `half` makes, and no function is called
//! but `half`.
//!
//! An outer branch may be written out more than once that way (the `0`
//! above), so it is only done where each branch that is copied is small:
//! see [`SMALL`]. `ALM_NO_FUSE` turns this and the expansion in lowering off.

use super::{Branch, Expr, Program, Step, Test};

/// The most a branch can be made of and still be written out more than once.
const SMALL: usize = 16;

pub fn enabled() -> bool {
    std::env::var_os("ALM_NO_FUSE").is_none()
}

/// Fuse every `case` of a `case` in the program.
pub fn fuse(program: &mut Program) {
    if !enabled() {
        return;
    }
    for function in &mut program.functions {
        if shadows(&function.params, &function.body) {
            continue;
        }
        let mut fuser = Fuser { counter: 0, known: Vec::new() };
        let body = std::mem::replace(&mut function.body, Expr::Unit);
        function.body = fuser.expr(body);
    }
    for value in &mut program.values {
        if shadows(&[], &value.body) {
            continue;
        }
        let mut fuser = Fuser { counter: 0, known: Vec::new() };
        let body = std::mem::replace(&mut value.body, Expr::Unit);
        value.body = fuser.expr(body);
    }
}

/// Whether a definition gives a name to something where that name already
/// stands for something else: `half x = case … of Just x -> …`.
///
/// Elm does not allow it, and this compiler, so far, does. A branch that is
/// moved into the branches of the `case` it asks about is, there, under the
/// names that `case` gives, and reads what it read only if none of them is a
/// name it reads: only if every name in the definition stands for one thing.
/// A definition where one does not is left as it was lowered.
fn shadows(params: &[String], body: &Expr) -> bool {
    // Adds the name to the ones that stand for something: whether it did
    // already.
    fn given<'e>(name: &'e str, scope: &mut Vec<&'e str>) -> bool {
        let again = scope.contains(&name);
        scope.push(name);
        again
    }
    fn walk<'e>(expr: &'e Expr, scope: &mut Vec<&'e str>) -> bool {
        let mark = scope.len();
        let found = match expr {
            Expr::Let { name, value, body } => walk(value, scope) || given(name, scope) || walk(body, scope),
            Expr::LetRec { bindings, body } => {
                bindings.iter().any(|(name, _)| given(name, scope))
                    || bindings.iter().any(|(_, value)| walk(value, scope))
                    || walk(body, scope)
            }
            Expr::Case { scrutinee, temp, branches } => {
                walk(scrutinee, scope)
                    || given(temp, scope)
                    || branches.iter().any(|branch| {
                        let mark = scope.len();
                        let found = branch.tests.iter().any(|(subject, test)| {
                            walk(subject, scope) || matches!(test, Test::Bind(name) if given(name, scope))
                        }) || branch.bindings.iter().any(|(name, path)| walk(path, scope) || given(name, scope))
                            || walk(&branch.body, scope);
                        scope.truncate(mark);
                        found
                    })
            }
            other => other.children().into_iter().any(|child| walk(child, scope)),
        };
        scope.truncate(mark);
        found
    }
    let mut scope: Vec<&str> = Vec::new();
    params.iter().any(|param| given(param, &mut scope)) || walk(body, &mut scope)
}

struct Fuser {
    /// Numbers the locals made here, within the definition: see
    /// `Lowerer::counter` for why not across the program.
    counter: usize,
    /// The locals a test has found to be of a constructor, in the branches
    /// being read: the name, and the constructor's index.
    known: Vec<(String, u32)>,
}

/// The `case` being moved inwards: what its subject is called, and its
/// branches.
struct Outer<'a> {
    temp: &'a str,
    branches: &'a [Branch],
}

/// What is to be seen of a value where a `case` asks about it.
enum Leaf<'a> {
    Ctor(u32, &'a [Expr]),
    Tuple(&'a [Expr]),
    /// A local that a test in an enclosing branch found to be of this
    /// constructor.
    Tested(u32),
    Bool(bool),
    Int(i64),
    /// A local nothing is known of: it still takes a branch that asks
    /// nothing.
    Local,
}

/// What a test comes to on a value that is there to see.
#[derive(PartialEq)]
enum Answer {
    Yes,
    No,
    Unknown,
}

impl Fuser {
    fn fresh(&mut self) -> String {
        self.counter += 1;
        format!("$f{}", self.counter)
    }

    fn expr(&mut self, expr: Expr) -> Expr {
        match expr {
            Expr::Case { scrutinee, temp, branches } => {
                let scrutinee = self.expr(*scrutinee);
                let branches = branches
                    .into_iter()
                    .map(|branch| {
                        let before = self.known.len();
                        self.learn(&branch.tests);
                        let branch = Branch {
                            tests: branch.tests,
                            bindings: branch.bindings,
                            body: self.expr(branch.body),
                        };
                        self.known.truncate(before);
                        branch
                    })
                    .collect::<Vec<_>>();
                self.case(scrutinee, temp, branches)
            }
            Expr::Let { name, value, body } => {
                let value = self.expr(*value);
                let body = self.expr(*body);
                self.bind(name, value, body)
            }
            other => map_children(other, &mut |child| self.expr(child)),
        }
    }

    /// What the tests of a branch say about locals, for as long as the branch
    /// is being read.
    fn learn(&mut self, tests: &[(Expr, Test)]) {
        for (subject, test) in tests {
            if let (Expr::Local(name), Test::IsCtor { index, .. }) = (subject, test) {
                self.known.push((name.clone(), *index));
            }
        }
    }

    fn leaf<'a>(&'a self, expr: &'a Expr) -> Option<Leaf<'a>> {
        Some(match expr {
            Expr::Ctor { index, args, .. } => Leaf::Ctor(*index, args),
            Expr::Tuple(items) => Leaf::Tuple(items),
            Expr::Bool(flag) => Leaf::Bool(*flag),
            Expr::Int(n) => Leaf::Int(*n),
            Expr::Local(name) => match self.known.iter().rev().find(|(known, _)| known == name) {
                Some((_, index)) => Leaf::Tested(*index),
                None => Leaf::Local,
            },
            _ => return None,
        })
    }

    /// A `case`, with its subject and its branches fused already.
    fn case(&mut self, scrutinee: Expr, temp: String, branches: Vec<Branch>) -> Expr {
        let outer = Outer { temp: &temp, branches: &branches };
        let mut uses = vec![0usize; branches.len()];
        let mut seen = 0;
        self.count(&scrutinee, &outer, &mut uses, &mut seen);
        let fits = branches
            .iter()
            .zip(&uses)
            .all(|(branch, &uses)| uses < 2 || branch_size(branch) <= SMALL);
        if seen == 0 || !fits {
            return Expr::Case { scrutinee: Box::new(scrutinee), temp, branches };
        }
        self.push(scrutinee, &outer)
    }

    /// `let name = value in body`, where `value` is a tuple or a constructor
    /// made for `body` to take apart: the parts, named, and nothing made.
    fn bind(&mut self, name: String, value: Expr, body: Expr) -> Expr {
        let keep = |name, value, body| Expr::Let { name, value: Box::new(value), body: Box::new(body) };
        // Only where there is one place the value comes from, so that `body`
        // (which is the rest of the function) is written once.
        let mut end = &value;
        while let Expr::Let { body, .. } = end {
            end = body;
        }
        if !matches!(end, Expr::Tuple(_) | Expr::Ctor { .. }) || !takes_apart(&body, &name) {
            return keep(name, value, body);
        }
        let branches = [Branch { tests: Vec::new(), bindings: Vec::new(), body }];
        self.push(value, &Outer { temp: &name, branches: &branches })
    }

    /// How often each of the outer branches would be written if the `case`
    /// moved into `subject`, and at how many places (`seen`) one of them
    /// would be chosen there and then.
    fn count(&mut self, subject: &Expr, outer: &Outer, uses: &mut [usize], seen: &mut usize) {
        match subject {
            Expr::Let { body, .. } | Expr::LetRec { body, .. } => self.count(body, outer, uses, seen),
            Expr::If { branches, otherwise } => {
                for (_, then) in branches {
                    self.count(then, outer, uses, seen);
                }
                self.count(otherwise, outer, uses, seen);
            }
            Expr::IfSame { then, otherwise, .. } => {
                self.count(then, outer, uses, seen);
                self.count(otherwise, outer, uses, seen);
            }
            Expr::Case { branches, .. } => {
                for branch in branches {
                    let before = self.known.len();
                    self.learn(&branch.tests);
                    self.count(&branch.body, outer, uses, seen);
                    self.known.truncate(before);
                }
            }
            Expr::Crash(_) => {}
            other => match self.leaf(other).and_then(|leaf| choose(&leaf, outer)) {
                Some(chosen) => {
                    uses[chosen] += 1;
                    *seen += 1;
                }
                None => uses.iter_mut().for_each(|uses| *uses += 1),
            },
        }
    }

    /// The outer `case` on `subject`, moved to where `subject` gets its
    /// value.
    fn push(&mut self, subject: Expr, outer: &Outer) -> Expr {
        match subject {
            Expr::Let { name, value, body } => {
                Expr::Let { name, value, body: Box::new(self.push(*body, outer)) }
            }
            Expr::LetRec { bindings, body } => {
                Expr::LetRec { bindings, body: Box::new(self.push(*body, outer)) }
            }
            Expr::If { branches, otherwise } => Expr::If {
                branches: branches
                    .into_iter()
                    .map(|(condition, then)| (condition, self.push(then, outer)))
                    .collect(),
                otherwise: Box::new(self.push(*otherwise, outer)),
            },
            Expr::IfSame { left, right, then, otherwise } => Expr::IfSame {
                left,
                right,
                then: Box::new(self.push(*then, outer)),
                otherwise: Box::new(self.push(*otherwise, outer)),
            },
            Expr::Case { scrutinee, temp, branches } => Expr::Case {
                scrutinee,
                temp,
                branches: branches
                    .into_iter()
                    .map(|branch| {
                        let before = self.known.len();
                        self.learn(&branch.tests);
                        let body = self.push(branch.body, outer);
                        self.known.truncate(before);
                        Branch { tests: branch.tests, bindings: branch.bindings, body }
                    })
                    .collect(),
            },
            Expr::Crash(message) => Expr::Crash(message),
            other => {
                let chosen = self.leaf(&other).and_then(|leaf| choose(&leaf, outer));
                match chosen {
                    Some(chosen) => self.taken(other, outer.temp, &outer.branches[chosen]),
                    None => Expr::Case {
                        scrutinee: Box::new(other),
                        temp: outer.temp.to_string(),
                        branches: outer.branches.to_vec(),
                    },
                }
            }
        }
    }

    /// The branch the value `subject` takes, with what the branch reads of
    /// the value put where it reads it.
    fn taken(&mut self, subject: Expr, temp: &str, branch: &Branch) -> Expr {
        let mut body = branch.body.clone();
        for (name, path) in branch.bindings.iter().rev() {
            body = Expr::Let { name: name.clone(), value: Box::new(path.clone()), body: Box::new(body) };
        }
        // The branch is the value itself: `Err e -> r`, where `r` is the
        // `Err e` there to see.
        if matches!(&body, Expr::Local(name) if name == temp) {
            return subject;
        }
        match subject {
            Expr::Ctor { name, index, args } => {
                let (lets, parts) = self.parts(args);
                let body = replace_parts(body, temp, &parts, false);
                let body = if mentions(&body, temp) {
                    Expr::Let {
                        name: temp.to_string(),
                        value: Box::new(Expr::Ctor { name, index, args: parts }),
                        body: Box::new(body),
                    }
                } else {
                    body
                };
                let_used(lets, body)
            }
            Expr::Tuple(items) => {
                let (lets, parts) = self.parts(items);
                let body = replace_parts(body, temp, &parts, true);
                let body = if mentions(&body, temp) {
                    Expr::Let {
                        name: temp.to_string(),
                        value: Box::new(Expr::Tuple(parts)),
                        body: Box::new(body),
                    }
                } else {
                    body
                };
                let_used(lets, body)
            }
            // A local or a literal: the name the branch has for it is
            // another name for the same.
            other => replace_local(body, temp, &other),
        }
    }

    /// The parts of a value being made, each as something that can be
    /// written wherever the part is read: itself when it is a literal, and
    /// otherwise a local named for it by one of the lets.
    fn parts(&mut self, parts: Vec<Expr>) -> (Vec<(String, Expr)>, Vec<Expr>) {
        let mut lets = Vec::new();
        let parts = parts
            .into_iter()
            .map(|part| match part {
                Expr::Bool(_) | Expr::Int(_) | Expr::Float(_) | Expr::Chr(_) | Expr::Unit => part,
                other => {
                    let name = self.fresh();
                    lets.push((name.clone(), other));
                    Expr::Local(name)
                }
            })
            .collect();
        (lets, parts)
    }
}

/// Which of the outer branches a value that is there to see takes, if every
/// test that decides it can be answered.
fn choose(leaf: &Leaf, outer: &Outer) -> Option<usize> {
    'branches: for (at, branch) in outer.branches.iter().enumerate() {
        let mut unknown = false;
        for (subject, test) in &branch.tests {
            match answer(leaf, outer.temp, subject, test) {
                Answer::Yes => {}
                Answer::No => continue 'branches,
                Answer::Unknown => unknown = true,
            }
        }
        // A branch not known to be passed over may be the one taken.
        return (!unknown).then_some(at);
    }
    None
}

fn answer(leaf: &Leaf, temp: &str, subject: &Expr, test: &Test) -> Answer {
    let yes = |flag: bool| if flag { Answer::Yes } else { Answer::No };
    // The test is on the value itself,
    if matches!(subject, Expr::Local(name) if name == temp) {
        return match (leaf, test) {
            (Leaf::Ctor(index, _), Test::IsCtor { index: wanted, .. })
            | (Leaf::Tested(index), Test::IsCtor { index: wanted, .. }) => yes(index == wanted),
            (Leaf::Bool(flag), Test::IsBool(wanted)) => yes(flag == wanted),
            (Leaf::Int(n), Test::IsInt(wanted)) => yes(n == wanted),
            _ => Answer::Unknown,
        };
    }
    // or on a part of it, which is there to see when the value is being made.
    let Expr::GetField { of, step } = subject else { return Answer::Unknown };
    if !matches!(&**of, Expr::Local(name) if name == temp) {
        return Answer::Unknown;
    }
    let part = match (leaf, step) {
        (Leaf::Ctor(_, args), Step::CtorArg(at)) => args.get(*at as usize),
        (Leaf::Tuple(items), Step::TupleField(at)) => items.get(*at as usize),
        _ => None,
    };
    match (part, test) {
        (Some(Expr::Ctor { index, .. }), Test::IsCtor { index: wanted, .. }) => yes(index == wanted),
        (Some(Expr::Bool(flag)), Test::IsBool(wanted)) => yes(flag == wanted),
        (Some(Expr::Int(n)), Test::IsInt(wanted)) => yes(n == wanted),
        _ => Answer::Unknown,
    }
}

/// `body` after the lets, less those that name something never read which
/// can be left out: see [`total`].
fn let_used(lets: Vec<(String, Expr)>, body: Expr) -> Expr {
    lets.into_iter().rev().fold(body, |body, (name, value)| {
        if matches!(&body, Expr::Local(local) if *local == name) {
            value
        } else if total(&value) && !mentions(&body, &name) {
            body
        } else {
            Expr::Let { name, value: Box::new(value), body: Box::new(body) }
        }
    })
}

/// Whether working `expr` out can do nothing but give a value: not crash,
/// and not go on for ever. Such an expression may be left out where nothing
/// reads what it gives. An answer of no is always right.
pub fn total(expr: &Expr) -> bool {
    match expr {
        Expr::Bool(_)
        | Expr::Int(_)
        | Expr::Float(_)
        | Expr::Str(_)
        | Expr::Chr(_)
        | Expr::Unit
        | Expr::Local(_)
        | Expr::Foreign { .. } => true,
        Expr::Closure { captures: items, .. }
        | Expr::Ctor { args: items, .. }
        | Expr::Tuple(items) => items.iter().all(total),
        Expr::Record(fields) => fields.iter().all(|(_, value)| total(value)),
        Expr::GetField { of, .. } | Expr::Access { record: of, .. } => total(of),
        Expr::Prim { op, args, .. } => {
            use super::PrimOp::*;
            // Not `//`, `/` and `^` only for want of having looked: equality
            // crashes on functions, and appending can run out of memory no
            // more than a constructor can.
            matches!(op, Add | Sub | Mul | Neg | Lt | Le | Gt | Ge | And | Or) && args.iter().all(total)
        }
        Expr::CallBuiltin { symbol, args } => {
            matches!(
                symbol.as_str(),
                "rtb$String$length" | "rtb$String$fromInt" | "rtb$String$fromFloat" | "rtk$Basics$not"
            ) && args.iter().all(total)
        }
        _ => false,
    }
}

/// Whether `body` reads `name` only to take it apart.
fn takes_apart(body: &Expr, name: &str) -> bool {
    match body {
        Expr::GetField { of, .. } if matches!(&**of, Expr::Local(local) if local == name) => true,
        Expr::Local(local) => local != name,
        _ => body.children().into_iter().all(|child| takes_apart(child, name)),
    }
}

fn mentions(expr: &Expr, name: &str) -> bool {
    match expr {
        Expr::Local(local) => local == name,
        _ => expr.children().into_iter().any(|child| mentions(child, name)),
    }
}

/// `expr` with each `temp.<n>` (an argument of a constructor, or with
/// `tuple` an item of one) as `parts[n]`.
fn replace_parts(expr: Expr, temp: &str, parts: &[Expr], tuple: bool) -> Expr {
    if let Expr::GetField { of, step } = &expr {
        if matches!(&**of, Expr::Local(local) if local == temp) {
            let at = match (step, tuple) {
                (Step::CtorArg(at), false) | (Step::TupleField(at), true) => Some(*at as usize),
                _ => None,
            };
            if let Some(part) = at.and_then(|at| parts.get(at)) {
                return part.clone();
            }
        }
    }
    map_children(expr, &mut |child| replace_parts(child, temp, parts, tuple))
}

/// `expr` with `with` wherever the local `temp` is read.
fn replace_local(expr: Expr, temp: &str, with: &Expr) -> Expr {
    match &expr {
        Expr::Local(local) if local == temp => with.clone(),
        _ => map_children(expr, &mut |child| replace_local(child, temp, with)),
    }
}

/// What an expression is made of, counted.
fn size(expr: &Expr) -> usize {
    1 + expr.children().into_iter().map(size).sum::<usize>()
}

fn branch_size(branch: &Branch) -> usize {
    size(&branch.body) + branch.bindings.iter().map(|(_, path)| size(path)).sum::<usize>()
}

/// `expr` with each expression it is made of put through `f`.
pub fn map_children(expr: Expr, f: &mut dyn FnMut(Expr) -> Expr) -> Expr {
    let all = |items: Vec<Expr>, f: &mut dyn FnMut(Expr) -> Expr| -> Vec<Expr> {
        items.into_iter().map(|item| f(item)).collect()
    };
    match expr {
        Expr::Bool(_)
        | Expr::Int(_)
        | Expr::Float(_)
        | Expr::Str(_)
        | Expr::Chr(_)
        | Expr::Unit
        | Expr::Local(_)
        | Expr::GlobalValue(_)
        | Expr::Foreign { .. }
        | Expr::Crash(_)
        | Expr::Word(_) => expr,
        Expr::Closure { function, captures } => Expr::Closure { function, captures: all(captures, f) },
        Expr::CallDirect { function, args } => Expr::CallDirect { function, args: all(args, f) },
        Expr::CallBuiltin { symbol, args } => Expr::CallBuiltin { symbol, args: all(args, f) },
        Expr::Prim { op, args, float, int } => Expr::Prim { op, args: all(args, f), float, int },
        Expr::Ctor { name, index, args } => Expr::Ctor { name, index, args: all(args, f) },
        Expr::List(items) => Expr::List(all(items, f)),
        Expr::Tuple(items) => Expr::Tuple(all(items, f)),
        Expr::TailCall { args } => Expr::TailCall { args: all(args, f) },
        Expr::CallClosure { function, args } => {
            let function = Box::new(f(*function));
            Expr::CallClosure { function, args: all(args, f) }
        }
        Expr::Record(fields) => {
            Expr::Record(fields.into_iter().map(|(name, value)| (name, f(value))).collect())
        }
        Expr::Update { record, fields, at, shape } => {
            let record = Box::new(f(*record));
            let fields = fields.into_iter().map(|(name, value)| (name, f(value))).collect();
            Expr::Update { record, fields, at, shape }
        }
        Expr::Access { record, field, at, shape } => {
            Expr::Access { record: Box::new(f(*record)), field, at, shape }
        }
        Expr::GetField { of, step } => Expr::GetField { of: Box::new(f(*of)), step },
        Expr::WordAdd(of, by) => Expr::WordAdd(Box::new(f(*of)), by),
        Expr::If { branches, otherwise } => {
            let branches =
                branches.into_iter().map(|(condition, then)| (f(condition), f(then))).collect();
            Expr::If { branches, otherwise: Box::new(f(*otherwise)) }
        }
        Expr::Let { name, value, body } => {
            let value = Box::new(f(*value));
            Expr::Let { name, value, body: Box::new(f(*body)) }
        }
        Expr::LetRec { bindings, body } => {
            let bindings = bindings.into_iter().map(|(name, value)| (name, f(value))).collect();
            Expr::LetRec { bindings, body: Box::new(f(*body)) }
        }
        Expr::Case { scrutinee, temp, branches } => {
            let scrutinee = Box::new(f(*scrutinee));
            let branches = branches
                .into_iter()
                .map(|branch| Branch {
                    tests: branch.tests.into_iter().map(|(subject, test)| (f(subject), test)).collect(),
                    bindings: branch.bindings.into_iter().map(|(name, path)| (name, f(path))).collect(),
                    body: f(branch.body),
                })
                .collect();
            Expr::Case { scrutinee, temp, branches }
        }
        Expr::IfSame { left, right, then, otherwise } => Expr::IfSame {
            left: Box::new(f(*left)),
            right: Box::new(f(*right)),
            then: Box::new(f(*then)),
            otherwise: Box::new(f(*otherwise)),
        },
    }
}
