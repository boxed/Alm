//! A lowered, backend-neutral IR sitting between the canonical AST and
//! code generation.
//!
//! The canonical AST is what the JS backend consumes directly; native
//! backends want the hard parts done first. Lowering performs:
//!
//! - **Closure conversion**: every lambda is lifted to a top-level
//!   [`Function`] with an explicit capture list; a lambda occurrence
//!   becomes [`Expr::Closure`].
//! - **Call resolution**: saturated calls to known functions become
//!   [`Expr::CallDirect`]; everything else goes through the generic
//!   [`Expr::CallClosure`] (the runtime's curried apply).
//! - **Pattern compilation**: `case` branches become explicit test lists
//!   over structural paths ([`Branch`]), the same shape the JS backend
//!   emits as `if` chains.
//! - **Tail recursion**: self tail calls are rewritten to
//!   [`Expr::TailCall`] and the function is marked `tail_recursive`, so a
//!   backend can emit a loop.
//!
//! The IR is untyped: values use a uniform boxed representation, exactly
//! like the JS backend's runtime conventions. Threading inferred types
//! through (for unboxing and monomorphization) is a later, separate step.

pub mod combinators;
pub mod fuse;
pub mod inline;
pub mod modulo_cons;
pub mod layout;
pub mod lower;
pub mod mono;

use std::fmt::Write;

/// A name the lowered program mentions: a field, a constructor, a value of
/// the runtime's.
///
/// Not the front end's `Name`, which is counted by one thread at a time: a
/// lowered program is read by every thread that generates code from it
/// (`generate::native`), and nothing in it may be something only one of
/// them can hold.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Name(std::sync::Arc<str>);

impl Name {
    pub fn from_str(text: &str) -> Name {
        Name(std::sync::Arc::from(text))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Name {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", &*self.0)
    }
}

impl std::fmt::Display for Name {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&crate::data::Name> for Name {
    fn from(name: &crate::data::Name) -> Name {
        Name::from_str(name.as_str())
    }
}

impl From<crate::data::Name> for Name {
    fn from(name: crate::data::Name) -> Name {
        Name::from_str(name.as_str())
    }
}

impl From<&str> for Name {
    fn from(text: &str) -> Name {
        Name::from_str(text)
    }
}

/// A lowered program is shared between threads as it is.
#[allow(dead_code)]
fn shared_between_threads(program: &Program) -> &(dyn Sync + '_) {
    program
}

#[derive(Debug, Clone)]
pub struct Program {
    /// All functions: top-level definitions, lifted lambdas, constructor
    /// wrappers, and field accessors.
    pub functions: Vec<Function>,
    /// Zero-argument top-level values, in initialization order.
    pub values: Vec<GlobalValue>,
    /// The entry module's `main`, if it has one.
    pub main: Option<String>,
}

impl Program {
    /// The program without what it never comes to: the functions and the
    /// top-level values that `main` does not mention, nor anything `main`
    /// mentions, and so on. What a program imports is mostly more than it
    /// uses (a library is imported whole and used in part), and what is
    /// dropped here is neither compiled nor linked, nor worked out when the
    /// program starts.
    ///
    /// An effect manager's registration (`$manager$...`) is where the
    /// runtime gets the manager's functions from, so it is a start too. A
    /// program without a `main` is left as it is.
    ///
    /// A top-level value nothing mentions is not worked out, then, and one
    /// that would crash does not: as in the JavaScript elm generates, which
    /// leaves the same definitions out. `ALM_KEEP_UNREACHED` keeps all.
    pub fn reached(mut self) -> Program {
        let Some(main) = self.main.clone() else { return self };
        if std::env::var_os("ALM_KEEP_UNREACHED").is_some() {
            return self;
        }
        fn mentioned<'a>(expr: &'a Expr, found: &mut Vec<&'a str>) {
            match expr {
                Expr::Closure { function, .. } | Expr::CallDirect { function, .. } => found.push(function),
                Expr::GlobalValue(name) => found.push(name),
                _ => {}
            }
            for child in expr.children() {
                mentioned(child, found);
            }
        }
        let (functions, values) = {
            let bodies: std::collections::HashMap<&str, (bool, usize, &Expr)> = self
                .functions
                .iter()
                .enumerate()
                .map(|(at, function)| (function.name.as_str(), (true, at, &function.body)))
                .chain(
                    self.values
                        .iter()
                        .enumerate()
                        .map(|(at, value)| (value.name.as_str(), (false, at, &value.body))),
                )
                .collect();
            let mut functions = vec![false; self.functions.len()];
            let mut values = vec![false; self.values.len()];
            let mut found: Vec<&str> = vec![main.as_str()];
            found.extend(
                self.values.iter().map(|value| value.name.as_str()).filter(|name| name.starts_with("$manager$")),
            );
            while let Some(name) = found.pop() {
                let Some(&(function, at, body)) = bodies.get(name) else { continue };
                let seen = if function { &mut functions[at] } else { &mut values[at] };
                if !std::mem::replace(seen, true) {
                    mentioned(body, &mut found);
                }
            }
            (functions, values)
        };
        let mut keep = functions.into_iter();
        self.functions.retain(|_| keep.next().unwrap());
        let mut keep = values.into_iter();
        self.values.retain(|_| keep.next().unwrap());
        self
    }
}

#[derive(Debug, Clone)]
pub struct Function {
    pub name: String,
    /// Capture parameters first, then the source-level arguments.
    pub params: Vec<String>,
    /// How many leading `params` are captures.
    pub captures: usize,
    /// When true the body contains `TailCall`s that re-enter this function
    /// with new (non-capture) arguments; backends should emit a loop.
    pub tail_recursive: bool,
    /// The parameters the type checker found to be a `Float`, by name. A
    /// backend may hold one as a double. Empty when lowering had no types.
    pub floats: Vec<String>,
    /// The parameters the type checker found to be an `Int`, by name. It is
    /// a hint: a backend that acts on it asks the words first.
    pub ints: Vec<String>,
    pub body: Expr,
}

#[derive(Debug, Clone)]
pub struct GlobalValue {
    pub name: String,
    pub body: Expr,
}

#[derive(Debug, Clone)]
pub enum Expr {
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Chr(char),
    Unit,
    /// A local variable: parameter, let binding, or pattern binding.
    Local(String),
    /// Reference to a zero-argument top-level value.
    GlobalValue(String),
    /// Allocate a closure over a function; `captures` fill the function's
    /// leading capture parameters. A top-level function used as a value is
    /// a closure with no captures.
    Closure {
        function: String,
        captures: Vec<Expr>,
    },
    /// Saturated call to a known function. Argument count always equals
    /// the function's parameter count (captures included for lifted
    /// lambdas — callers of `CallDirect` never pass captures, lowering
    /// only emits it for functions whose captures are empty).
    CallDirect {
        function: String,
        args: Vec<Expr>,
    },
    /// Call through a function value; the runtime's generic apply deals
    /// with partial and over-application.
    CallClosure {
        function: Box<Expr>,
        args: Vec<Expr>,
    },
    /// Saturated call to a built-in kernel function via its exported
    /// symbol, bypassing the closure/apply machinery. The symbol is
    /// `available_externally` in the merged runtime bitcode, so the
    /// optimizer can inline it into generated code.
    CallBuiltin {
        symbol: String,
        args: Vec<Expr>,
    },
    /// A value provided by the runtime kernel (built-in modules), e.g.
    /// `String.fromInt`. Its arity is unknown to the compiler.
    Foreign {
        module: Name,
        name: Name,
    },
    /// Operators the backends inline. `And`/`Or` short-circuit: the second
    /// argument must only be evaluated if needed.
    Prim {
        op: PrimOp,
        args: Vec<Expr>,
        /// The operands (of arithmetic, of a comparison) are known to be
        /// `Float`s: the type checker said so, or the operator is `/`. A
        /// backend may then work on doubles without asking each operand what
        /// it is. Such an operand can still be a number written without a
        /// point (`x : Float`, `x = 3`), held as an Int.
        float: bool,
        /// The operands are `Int`s, the type checker said. A backend still
        /// asks, since a word that is not one costs nothing to send the long
        /// way round, but may take it that the answer is yes.
        int: bool,
    },
    /// Construct a custom type value.
    Ctor {
        name: Name,
        index: u32,
        args: Vec<Expr>,
    },
    List(Vec<Expr>),
    /// Two or three elements.
    Tuple(Vec<Expr>),
    Record(Vec<(Name, Expr)>),
    Update {
        record: Box<Expr>,
        fields: Vec<(Name, Expr)>,
        /// Where each of `fields` is in the record, when the type checker
        /// knows every field the record has: see `Access::at`.
        at: Option<Vec<u32>>,
        /// Every field the record has, in order of name, when `at` is known.
        shape: Option<std::sync::Arc<[Name]>>,
    },
    Access {
        record: Box<Expr>,
        field: Name,
        /// Where the field is among the record's fields in order of name,
        /// when the type checker knows every field the record has (its type
        /// is a record with no row variable). A backend that lays a record's
        /// fields out in that order finds the field there.
        at: Option<u32>,
        /// Every field the record has, in order of name, when `at` is known:
        /// what a backend that marks a record with its shape looks for.
        shape: Option<std::sync::Arc<[Name]>>,
    },
    /// Structural access produced by pattern compilation.
    GetField {
        of: Box<Expr>,
        step: Step,
    },
    If {
        branches: Vec<(Expr, Expr)>,
        otherwise: Box<Expr>,
    },
    Let {
        name: String,
        value: Box<Expr>,
        body: Box<Expr>,
    },
    /// Mutually recursive local closures. Every binding is a `Closure`
    /// whose captures may reference the bound names; backends allocate all
    /// closures first and then patch the recursive capture slots.
    LetRec {
        bindings: Vec<(String, Expr)>,
        body: Box<Expr>,
    },
    /// Pattern match: bind the scrutinee to `temp`, then take the first
    /// branch whose tests all pass. Exhaustiveness checking guarantees
    /// some branch matches.
    Case {
        scrutinee: Box<Expr>,
        temp: String,
        branches: Vec<Branch>,
    },
    /// Re-enter the enclosing `tail_recursive` function with new values
    /// for its non-capture parameters.
    TailCall {
        args: Vec<Expr>,
    },
    /// Unreachable (missing case branch — a compiler bug if ever hit).
    Crash(String),
    /// A machine word that is not a value: the address of the element a list
    /// cursor is at. Only ever held in a local or handed to the runtime as one.
    Word(u64),
    /// A word and a constant, added.
    WordAdd(Box<Expr>, u64),
    /// `then` if the two are the same word, `otherwise` if they are not.
    IfSame {
        left: Box<Expr>,
        right: Box<Expr>,
        then: Box<Expr>,
        otherwise: Box<Expr>,
    },
}

impl Expr {
    /// The expressions this one is made of, in no particular order.
    pub fn children(&self) -> Vec<&Expr> {
        match self {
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
            | Expr::Word(_) => Vec::new(),
            Expr::Closure { captures: items, .. }
            | Expr::CallDirect { args: items, .. }
            | Expr::CallBuiltin { args: items, .. }
            | Expr::Prim { args: items, .. }
            | Expr::Ctor { args: items, .. }
            | Expr::List(items)
            | Expr::Tuple(items)
            | Expr::TailCall { args: items } => items.iter().collect(),
            Expr::CallClosure { function, args } => {
                std::iter::once(&**function).chain(args.iter()).collect()
            }
            Expr::Record(fields) => fields.iter().map(|(_, value)| value).collect(),
            Expr::Update { record, fields, .. } => {
                std::iter::once(&**record).chain(fields.iter().map(|(_, value)| value)).collect()
            }
            Expr::Access { record: of, .. } | Expr::GetField { of, .. } | Expr::WordAdd(of, _) => {
                vec![&**of]
            }
            Expr::If { branches, otherwise } => branches
                .iter()
                .flat_map(|(condition, then)| [condition, then])
                .chain(std::iter::once(&**otherwise))
                .collect(),
            Expr::Let { value, body, .. } => vec![&**value, &**body],
            Expr::LetRec { bindings, body } => {
                bindings.iter().map(|(_, value)| value).chain(std::iter::once(&**body)).collect()
            }
            Expr::Case { scrutinee, branches, .. } => {
                let mut all = vec![&**scrutinee];
                for branch in branches {
                    all.extend(branch.tests.iter().map(|(subject, _)| subject));
                    all.extend(branch.bindings.iter().map(|(_, value)| value));
                    all.push(&branch.body);
                }
                all
            }
            Expr::IfSame { left, right, then, otherwise } => {
                vec![&**left, &**right, &**then, &**otherwise]
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct Branch {
    /// All must pass, in order, for the branch to be taken.
    pub tests: Vec<(Expr, Test)>,
    pub bindings: Vec<(String, Expr)>,
    pub body: Expr,
}

#[derive(Debug, Clone)]
pub enum Test {
    IsCtor { name: Name, index: u32 },
    IsBool(bool),
    IsInt(i64),
    IsChr(char),
    IsStr(String),
    IsCons,
    IsNil,
    /// Not a test: names the subject, for the tests and bindings after it and
    /// for the branch. This is how a branch works something out once that
    /// several of its tests need — the next place of a list cursor.
    Bind(String),
    /// The subject is the same word as this local.
    Same(String),
    /// The subject is not the same word as this local.
    Differs(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    CtorArg(u32),
    TupleField(u32),
    ListHead,
    ListTail,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrimOp {
    Add,
    Sub,
    Mul,
    FDiv,
    IDiv,
    Pow,
    Neg,
    Eq,
    NotEq,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
    Append,
    Cons,
}

impl PrimOp {
    pub fn name(self) -> &'static str {
        match self {
            PrimOp::Add => "add",
            PrimOp::Sub => "sub",
            PrimOp::Mul => "mul",
            PrimOp::FDiv => "fdiv",
            PrimOp::IDiv => "idiv",
            PrimOp::Pow => "pow",
            PrimOp::Neg => "neg",
            PrimOp::Eq => "eq",
            PrimOp::NotEq => "neq",
            PrimOp::Lt => "lt",
            PrimOp::Le => "le",
            PrimOp::Gt => "gt",
            PrimOp::Ge => "ge",
            PrimOp::And => "and",
            PrimOp::Or => "or",
            PrimOp::Append => "append",
            PrimOp::Cons => "cons",
        }
    }
}

// PRETTY PRINTING — a stable textual form for tests and debugging.

impl Program {
    pub fn to_pretty(&self) -> String {
        let mut out = String::new();
        for function in &self.functions {
            let mut params = Vec::new();
            for (i, p) in function.params.iter().enumerate() {
                if i < function.captures {
                    params.push(format!("^{}", p));
                } else {
                    params.push(p.clone());
                }
            }
            writeln!(
                out,
                "function{} {}({}):",
                if function.tail_recursive { " (tail)" } else { "" },
                function.name,
                params.join(", ")
            )
            .unwrap();
            print_expr(&mut out, &function.body, 1);
            out.push('\n');
        }
        for value in &self.values {
            writeln!(out, "value {}:", value.name).unwrap();
            print_expr(&mut out, &value.body, 1);
            out.push('\n');
        }
        if let Some(main) = &self.main {
            writeln!(out, "main = {}", main).unwrap();
        }
        out
    }
}

fn indent(out: &mut String, level: usize) {
    for _ in 0..level {
        out.push_str("  ");
    }
}

fn print_expr(out: &mut String, expr: &Expr, level: usize) {
    indent(out, level);
    match expr {
        Expr::Let { name, value, body } => {
            writeln!(out, "let {} =", name).unwrap();
            print_expr(out, value, level + 1);
            indent(out, level);
            out.push_str("in\n");
            print_expr(out, body, level);
        }
        Expr::LetRec { bindings, body } => {
            out.push_str("letrec\n");
            for (name, value) in bindings {
                indent(out, level + 1);
                writeln!(out, "{} = {}", name, inline_expr(value)).unwrap();
            }
            indent(out, level);
            out.push_str("in\n");
            print_expr(out, body, level);
        }
        Expr::If {
            branches,
            otherwise,
        } => {
            for (condition, branch) in branches {
                writeln!(out, "if {} then", inline_expr(condition)).unwrap();
                print_expr(out, branch, level + 1);
                indent(out, level);
                out.push_str("else ");
                out.push('\n');
            }
            print_expr(out, otherwise, level + 1);
        }
        Expr::Case {
            scrutinee,
            temp,
            branches,
        } => {
            writeln!(out, "case {} = {} of", temp, inline_expr(scrutinee)).unwrap();
            for branch in branches {
                indent(out, level + 1);
                let tests: Vec<String> = branch
                    .tests
                    .iter()
                    .map(|(subject, test)| {
                        format!("{} {}", print_test(test), inline_expr(subject))
                    })
                    .collect();
                if tests.is_empty() {
                    out.push_str("otherwise");
                } else {
                    write!(out, "when {}", tests.join(" && ")).unwrap();
                }
                if !branch.bindings.is_empty() {
                    let bindings: Vec<String> = branch
                        .bindings
                        .iter()
                        .map(|(name, path)| format!("{} = {}", name, inline_expr(path)))
                        .collect();
                    write!(out, " [{}]", bindings.join(", ")).unwrap();
                }
                out.push_str(" ->\n");
                print_expr(out, &branch.body, level + 2);
            }
        }
        _ => {
            out.push_str(&inline_expr(expr));
            out.push('\n');
        }
    }
}

fn print_test(test: &Test) -> String {
    match test {
        Test::IsCtor { name, index } => format!("is-ctor[{} #{}]", name, index),
        Test::IsBool(b) => format!("is-{}", b),
        Test::IsInt(n) => format!("is-int[{}]", n),
        Test::IsChr(c) => format!("is-chr[{}]", c),
        Test::IsStr(s) => format!("is-str[{:?}]", s),
        Test::IsCons => "is-cons".to_string(),
        Test::IsNil => "is-nil".to_string(),
        Test::Bind(name) => format!("as {}", name),
        Test::Same(name) => format!("same-as {}", name),
        Test::Differs(name) => format!("differs-from {}", name),
    }
}

fn print_step(step: Step) -> String {
    match step {
        Step::CtorArg(i) => format!("arg{}", i),
        Step::TupleField(i) => format!("item{}", i),
        Step::ListHead => "head".to_string(),
        Step::ListTail => "tail".to_string(),
    }
}

fn inline_list(items: &[Expr]) -> String {
    items.iter().map(inline_expr).collect::<Vec<_>>().join(" ")
}

fn inline_expr(expr: &Expr) -> String {
    match expr {
        Expr::Bool(b) => b.to_string(),
        Expr::Int(n) => n.to_string(),
        Expr::Float(f) => format!("{}f", f),
        Expr::Str(s) => format!("{:?}", s),
        Expr::Chr(c) => format!("{:?}", c),
        Expr::Unit => "unit".to_string(),
        Expr::Local(name) => name.clone(),
        Expr::GlobalValue(name) => format!("(global {})", name),
        Expr::Closure { function, captures } => {
            if captures.is_empty() {
                format!("(closure {})", function)
            } else {
                format!("(closure {} [{}])", function, inline_list(captures))
            }
        }
        Expr::CallDirect { function, args } => {
            format!("(call {} {})", function, inline_list(args))
        }
        Expr::CallClosure { function, args } => {
            format!("(apply {} {})", inline_expr(function), inline_list(args))
        }
        Expr::CallBuiltin { symbol, args } => {
            format!("(builtin {} {})", symbol, inline_list(args))
        }
        Expr::Foreign { module, name } => format!("(foreign {}.{})", module, name),
        Expr::Prim { op, args, float, .. } => {
            // `/` is of Floats always, and says so by its name.
            let of = if *float && *op != PrimOp::FDiv { "." } else { "" };
            format!("({}{} {})", op.name(), of, inline_list(args))
        }
        Expr::Ctor { name, index, args } => {
            if args.is_empty() {
                format!("(ctor {} #{})", name, index)
            } else {
                format!("(ctor {} #{} {})", name, index, inline_list(args))
            }
        }
        Expr::List(items) => format!("(list {})", inline_list(items)),
        Expr::Tuple(items) => format!("(tuple {})", inline_list(items)),
        Expr::Record(fields) => {
            let rendered: Vec<String> = fields
                .iter()
                .map(|(name, value)| format!("({} {})", name, inline_expr(value)))
                .collect();
            format!("(record {})", rendered.join(" "))
        }
        Expr::Update { record, fields, .. } => {
            let rendered: Vec<String> = fields
                .iter()
                .map(|(name, value)| format!("({} {})", name, inline_expr(value)))
                .collect();
            format!("(update {} {})", inline_expr(record), rendered.join(" "))
        }
        Expr::Access { record, field, .. } => {
            format!("(access {} {})", inline_expr(record), field)
        }
        Expr::GetField { of, step } => {
            format!("(get {} {})", inline_expr(of), print_step(*step))
        }
        Expr::TailCall { args } => format!("(tail-call {})", inline_list(args)),
        Expr::Crash(message) => format!("(crash {:?})", message),
        Expr::Word(word) => format!("(word {})", word),
        Expr::WordAdd(word, by) => format!("(word+ {} {})", inline_expr(word), by),
        Expr::IfSame { left, right, then, otherwise } => format!(
            "(if-same {} {} {} {})",
            inline_expr(left),
            inline_expr(right),
            inline_expr(then),
            inline_expr(otherwise)
        ),
        // Compound forms inside an inline position: render on one line.
        Expr::Let { .. }
        | Expr::LetRec { .. }
        | Expr::If { .. }
        | Expr::Case { .. } => {
            let mut nested = String::new();
            print_expr(&mut nested, expr, 0);
            format!(
                "({})",
                nested
                    .lines()
                    .map(str::trim)
                    .collect::<Vec<_>>()
                    .join(" ")
            )
        }
    }
}
