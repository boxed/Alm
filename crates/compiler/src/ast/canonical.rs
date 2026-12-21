//! Port of `AST.Canonical` — the AST after name resolution.
//!
//! Variables are resolved to their homes (local, top-level, foreign module,
//! or constructor), binop chains are rebuilt into trees using precedence
//! and associativity, and type aliases are expanded away.

use crate::data::Name;
use crate::reporting::{Located, Region};
use std::rc::Rc;

pub type Expr = Located<Expr_>;

#[derive(Debug, Clone)]
pub enum Expr_ {
    VarLocal(Name),
    VarTopLevel(Name),
    /// A value from a built-in module, e.g. `VarForeign("List", "map")`.
    VarForeign(Name, Name),
    /// A constructor reference: (union home module, union name, ctor).
    VarCtor(Name, Name, Ctor),
    Chr(char),
    Str(String),
    Int(i64),
    Float(f64),
    List(Vec<Expr>),
    Negate(Box<Expr>),
    /// op, home module, function name, left, right.
    Binop(Name, Name, Name, Box<Expr>, Box<Expr>),
    Lambda(Vec<Pattern>, Box<Expr>),
    Call(Box<Expr>, Vec<Expr>),
    If(Vec<(Expr, Expr)>, Box<Expr>),
    /// Sequential, dependency-ordered declarations. Mutually recursive
    /// groups are only legal if every member is a function.
    Let(Vec<LetDecl>, Box<Expr>),
    Case(Box<Expr>, Vec<(Pattern, Expr)>),
    Accessor(Name),
    Access(Box<Expr>, Located<Name>),
    Update(Box<Expr>, Vec<(Located<Name>, Expr)>),
    Record(Vec<(Located<Name>, Expr)>),
    Unit,
    Tuple(Box<Expr>, Box<Expr>, Vec<Expr>),
    /// A `[glsl| ... |]` WebGL shader literal.
    Shader(crate::ast::source::Shader),
}

#[derive(Debug, Clone)]
pub enum LetDecl {
    /// A definition that does not reference itself.
    Def(Def),
    /// One or more definitions that reference each other; all functions.
    Recursive(Vec<Def>),
    Destruct(Pattern, Expr),
}

#[derive(Debug, Clone)]
pub struct Def {
    pub name: Located<Name>,
    pub args: Vec<Pattern>,
    pub body: Expr,
    pub annotation: Option<Type>,
}

/// Everything the compiler needs to know about a constructor occurrence.
#[derive(Debug, Clone)]
pub struct Ctor {
    pub name: Name,
    pub index: u32,
    pub arity: u32,
    /// Number of constructors in the union — lets codegen skip tag tests
    /// when a union has a single constructor.
    pub num_ctors: u32,
}

pub type Pattern = Located<Pattern_>;

#[derive(Debug, Clone)]
pub enum Pattern_ {
    Anything,
    Var(Name),
    Record(Vec<Located<Name>>),
    Alias(Box<Pattern>, Located<Name>),
    Unit,
    Tuple(Box<Pattern>, Box<Pattern>, Vec<Pattern>),
    /// home module, union name, ctor info, argument patterns.
    Ctor(Name, Name, Ctor, Vec<Pattern>),
    List(Vec<Pattern>),
    Cons(Box<Pattern>, Box<Pattern>),
    Chr(char),
    Str(String),
    Int(i64),
}

// TYPES

/// The recursive positions are `Rc`-shared so that cloning a `Type` is O(1)
/// (a refcount bump) and structurally-identical subtrees are physically shared
/// rather than duplicated. Deeply-nested type aliases (records within records)
/// otherwise expand into a fully-duplicated tree — a small type with a few
/// hundred distinct subtrees can balloon into hundreds of thousands of nodes
/// (elm-athlete's `computeBlock`), exhausting memory during specialization.
/// `Rc` keeps the DAG shared. Structural `PartialEq`/`Eq`/`Hash` are preserved
/// (they delegate through the `Rc`), so types remain usable as map keys.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Type {
    Var(Name),
    Lambda(Rc<Type>, Rc<Type>),
    /// home module, type name, arguments. Aliases are already expanded.
    Type(Name, Name, Rc<Vec<Type>>),
    Record(Rc<Vec<(Name, Type)>>, Option<Name>),
    Unit,
    Tuple(Rc<Type>, Rc<Type>, Option<Rc<Type>>),
}

// MODULE

#[derive(Debug, Clone)]
pub struct Module {
    pub name: Name,
    /// Top-level definitions sorted into dependency order. Each group is
    /// either a single definition or a set of mutually recursive functions.
    pub decls: Vec<DeclGroup>,
    pub unions: Vec<Union>,
    pub ports: Vec<PortDecl>,
    /// `effect module` manager, if this is an effect module. The home is
    /// `Module.name`.
    pub manager: Option<Manager>,
    /// Where an operator was written as a value, `(+)`, and which one. Such a
    /// reference is canonicalized to a plain variable naming the operator's
    /// function (`Basics.add`), which is all code generation wants; a type
    /// error still has to call it `(+)`, as elm's `Can.VarOperator` lets it.
    pub operator_refs: std::collections::HashMap<crate::reporting::annotation::Region, Name>,
    /// The `<`, `>`, `<=` and `>=` applications, by their own region, whose
    /// operands are `Int`, `Float`, `Char` or `String`: the ones the JavaScript
    /// backend may compile to the native operator instead of `_Utils_cmp`. And
    /// the `==` and `/=` applications on `Int`, `Float`, `String` or `Bool`,
    /// which are `===` and `!==` instead of `_Utils_eq`.
    /// Filled in once the module has been type checked, and empty until then
    /// — which is always safe, since the kernel comparison is right for every
    /// type.
    ///
    /// This is the one fact about expression types the JavaScript backend
    /// wants. Handing it the type of *every* expression instead cost a quarter
    /// of type checking to answer the same question.
    pub scalar_comparisons: std::collections::HashSet<crate::reporting::annotation::Region>,
}

#[derive(Debug, Clone)]
pub struct PortDecl {
    pub name: Name,
    pub tipe: Type,
}

/// A canonicalized effect manager: the user type name(s) it wraps into
/// `Cmd`/`Sub` leaves. Home is the enclosing module's name.
#[derive(Debug, Clone)]
pub enum Manager {
    Cmd(Name),
    Sub(Name),
    Fx(Name, Name),
}

#[derive(Debug, Clone)]
pub enum DeclGroup {
    /// Definition that does not reference itself.
    Value(Def),
    /// One or more definitions that reference each other (or themselves).
    Recursive(Vec<Def>),
}

#[derive(Debug, Clone)]
pub struct Union {
    pub name: Name,
    pub vars: Vec<Name>,
    pub ctors: Vec<UnionCtor>,
}

#[derive(Debug, Clone)]
pub struct UnionCtor {
    pub name: Name,
    pub index: u32,
    pub args: Vec<Type>,
    pub region: Region,
}
