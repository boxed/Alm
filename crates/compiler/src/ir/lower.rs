//! Lowering: canonical AST → backend-neutral IR.
//!
//! See the module docs in `ir` for what lowering does. The pattern
//! compilation and tail-call detection deliberately mirror the JS
//! backend (`generate`), so both backends agree on semantics.

use std::collections::{BTreeSet, HashMap, HashSet};

use crate::ast::canonical as can;
use crate::data::fxhash::FxHashMap;
use crate::data::Name;
use crate::reporting::annotation::Region;

use super::{Branch, Expr, Function, GlobalValue, PrimOp, Program, Step, Test};

/// The type of every expression of a module by where it is, as the type
/// checker gives it (`CheckedProject::node_types`).
pub type NodeTypes = FxHashMap<Region, can::Type>;

fn is_float(tipe: &can::Type) -> bool {
    matches!(tipe, can::Type::Type(home, name, args)
        if args.is_empty() && home.as_str() == "Basics" && name.as_str() == "Float")
}

fn is_int(tipe: &can::Type) -> bool {
    matches!(tipe, can::Type::Type(home, name, args)
        if args.is_empty() && home.as_str() == "Basics" && name.as_str() == "Int")
}

/// What a top-level definition is, if it is a number or a character written
/// out: `maxIter = 100`. A use of its name is then that literal, where it
/// would have been a read of the global that holds it, and what is done with
/// it (a comparison in a loop, say) is done with a constant.
fn literal_of(body: &can::Expr) -> Option<Expr> {
    match &body.value {
        can::Expr_::Int(n) => Some(Expr::Int(*n)),
        can::Expr_::Float(f) => Some(Expr::Float(*f)),
        can::Expr_::Chr(c) => Some(Expr::Chr(*c)),
        can::Expr_::Negate(inner) => match literal_of(inner)? {
            Expr::Int(n) => Some(Expr::Int(n.wrapping_neg())),
            Expr::Float(f) => Some(Expr::Float(-f)),
            _ => None,
        },
        _ => None,
    }
}

pub fn lower_project(modules: &[can::Module]) -> Program {
    lower_project_typed(modules, &HashMap::new())
}

/// `lower_project`, told the type of each expression: arithmetic and
/// comparisons of `Float`s are marked as that (`Expr::Prim::float`), and so
/// are the parameters that are `Float`s (`Function::floats`). A module
/// without types is lowered without the marks.
pub fn lower_project_typed(modules: &[can::Module], types: &HashMap<Name, NodeTypes>) -> Program {
    let mut arities: HashMap<(Name, Name), usize> = HashMap::new();
    let mut constants: HashMap<(Name, Name), Expr> = HashMap::new();
    for module in modules {
        for group in &module.decls {
            for def in group_defs(group) {
                arities.insert(
                    (module.name.clone(), def.name.value.clone()),
                    def_arity(def),
                );
                if def.args.is_empty() {
                    if let Some(literal) = literal_of(&def.body) {
                        constants.insert((module.name.clone(), def.name.value.clone()), literal);
                    }
                }
            }
        }
        // Effect modules' synthetic `command`/`subscription` helpers (arity 1),
        // so references in the module body resolve like any top-level function.
        if let Some(manager) = &module.manager {
            let (has_cmd, has_sub) = match manager {
                can::Manager::Cmd(_) => (true, false),
                can::Manager::Sub(_) => (false, true),
                can::Manager::Fx(_, _) => (true, true),
            };
            if has_cmd {
                arities.insert((module.name.clone(), Name::from("command")), 1);
            }
            if has_sub {
                arities.insert((module.name.clone(), Name::from("subscription")), 1);
            }
        }
    }

    let mut lowerer = Lowerer {
        types: None,
        arities,
        constants,
        module: Name::from(""),
        current_global: String::new(),
        counter: 0,
        functions: Vec::new(),
        values: Vec::new(),
        synthesized: HashSet::new(),
        cursors: HashMap::new(),
        own: None,
        float_nodes: HashSet::new(),
        int_nodes: HashSet::new(),
        float_args: HashMap::new(),
        int_args: HashMap::new(),
        fuse: super::fuse::enabled(),
    };

    for module in modules {
        lowerer.module = module.name.clone();
        lowerer.types = types.get(&module.name);
        lowerer.float_nodes.clear();
        lowerer.int_nodes.clear();
        lowerer.float_args.clear();
        lowerer.int_args.clear();
        for (region, tipe) in types.get(&module.name).into_iter().flatten() {
            if is_float(tipe) {
                lowerer.float_nodes.insert(*region);
            }
            if is_int(tipe) {
                lowerer.int_nodes.insert(*region);
            }
            // A function: which of its arguments are Floats, if any is.
            let mut args = Vec::new();
            let mut int_args = Vec::new();
            let mut rest = tipe;
            while let can::Type::Lambda(arg, result) = rest {
                args.push(is_float(arg));
                int_args.push(is_int(arg));
                rest = result;
            }
            if args.contains(&true) {
                lowerer.float_args.insert(*region, args);
            }
            if int_args.contains(&true) {
                lowerer.int_args.insert(*region, int_args);
            }
        }
        for group in &module.decls {
            for def in group_defs(group) {
                lowerer.top_level_def(def);
            }
        }
    }

    // Effect modules: synthesize the `command`/`subscription` leaf helpers and
    // a registration initializer, so the reified-task runtime can wire up each
    // manager. (The JS backend does this directly from the canonical AST.)
    for module in modules {
        let manager = match &module.manager {
            Some(m) => m,
            None => continue,
        };
        let home = module.name.clone();
        let home_str = home.as_str().to_string();

        // `command v` / `subscription v` = alm_effect_leaf "Home" v.
        let mut add_leaf = |kind: &str| {
            lowerer.functions.push(Function {
                name: global_name(&home, &Name::from(kind)),
                params: vec!["v".to_string()],
                captures: 0,
                tail_recursive: false,
                floats: Vec::new(),
                ints: Vec::new(),
                body: Expr::CallBuiltin {
                    symbol: "alm_effect_leaf".to_string(),
                    args: vec![Expr::Str(home_str.clone()), Expr::Local("v".to_string())],
                },
            });
        };
        let (has_cmd, has_sub) = match manager {
            can::Manager::Cmd(_) => (true, false),
            can::Manager::Sub(_) => (false, true),
            can::Manager::Fx(_, _) => (true, true),
        };
        if has_cmd {
            add_leaf("command");
        }
        if has_sub {
            add_leaf("subscription");
        }

        // Reference a manager entry point: a plain value (init) as a global, a
        // function (onEffects/cmdMap/...) as a zero-capture closure. Missing
        // (a Cmd-only manager has no subMap) becomes unit.
        let entry = |lowerer: &Lowerer, name: &str| -> Expr {
            let n = Name::from(name);
            match lowerer.arities.get(&(home.clone(), n.clone())) {
                Some(0) | None => Expr::GlobalValue(global_name(&home, &n)),
                Some(_) => Expr::Closure {
                    function: global_name(&home, &n),
                    captures: vec![],
                },
            }
        };
        let cmd_map = if has_cmd { entry(&lowerer, "cmdMap") } else { Expr::Unit };
        let sub_map = if has_sub { entry(&lowerer, "subMap") } else { Expr::Unit };
        let reg = Expr::CallBuiltin {
            symbol: "alm_register_manager".to_string(),
            args: vec![
                Expr::Str(home_str.clone()),
                entry(&lowerer, "init"),
                entry(&lowerer, "onEffects"),
                entry(&lowerer, "onSelfMsg"),
                cmd_map,
                sub_map,
            ],
        };
        lowerer.values.push(GlobalValue {
            name: format!("$manager${}", mangle_module(&home)),
            body: reg,
        });
    }

    // The entry module is last in dependency order; expose its `main`
    // when it is a plain value.
    let main = modules.last().and_then(|module| {
        module.decls.iter().flat_map(group_defs).find_map(|def| {
            (def.name.value.as_str() == "main" && def_arity(def) == 0)
                .then(|| global_name(&module.name, &def.name.value))
        })
    });

    let mut program = Program {
        functions: lowerer.functions,
        values: lowerer.values,
        main,
    }
    .reached();
    super::fuse::fuse(&mut program);
    // Again: a function written out wherever it was called is one nothing
    // calls.
    program.reached()
}

fn group_defs(group: &can::DeclGroup) -> &[can::Def] {
    match group {
        can::DeclGroup::Value(def) => std::slice::from_ref(def),
        can::DeclGroup::Recursive(defs) => defs,
    }
}

/// The number of arguments a definition takes, seeing through
/// `f = \a b -> ...` the same way the JS backend does.
fn def_arity(def: &can::Def) -> usize {
    if !def.args.is_empty() {
        return def.args.len();
    }
    if let can::Expr_::Lambda(args, _) = &def.body.value {
        return args.len();
    }
    0
}

/// A definition's argument patterns and function body, if it is a function.
fn def_function(def: &can::Def) -> Option<(&[can::Pattern], &can::Expr)> {
    if !def.args.is_empty() {
        return Some((&def.args, &def.body));
    }
    if let can::Expr_::Lambda(args, body) = &def.body.value {
        return Some((args, body));
    }
    None
}

fn mangle_module(name: &Name) -> String {
    format!("${}", name.as_str().replace('.', "$"))
}

fn global_name(module: &Name, name: &Name) -> String {
    format!("{}${}", mangle_module(module), name)
}

/// How a definition refers to itself in its own body.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SelfKind {
    TopLevel,
    Local,
}

/// Whether saturated self-calls in tail position should become `TailCall`.
enum TailCtx {
    No,
    Loop {
        name: Name,
        kind: SelfKind,
        arity: usize,
        /// The function conses onto its own result (`x :: f rest`) and has been
        /// made a loop that carries the front of that result along, in a buffer
        /// that is its first parameter: tail recursion modulo cons. A cons onto
        /// a self-call pushes and goes round again, and every other way out of
        /// the function puts the buffer in front of what it returns.
        onto: bool,
    },
}

/// The buffer parameter of a function that loops modulo cons. Not a name an
/// Elm variable can have.
const BUF: &str = "$buf";

impl SelfKind {
    fn as_ref(self) -> crate::generate::list_cursor::SelfRef {
        match self {
            SelfKind::TopLevel => crate::generate::list_cursor::SelfRef::TopLevel,
            SelfKind::Local => crate::generate::list_cursor::SelfRef::Local,
        }
    }
}

struct Lowerer<'t> {
    /// The type of each expression of the current module, if lowering was
    /// given them.
    types: Option<&'t NodeTypes>,
    /// Arity of every user-defined top-level definition, across modules.
    arities: HashMap<(Name, Name), usize>,
    /// The top-level definitions that are a literal (`literal_of`).
    constants: HashMap<(Name, Name), Expr>,
    module: Name,
    /// Global name of the top-level definition being lowered; lifted
    /// functions are named under it.
    current_global: String,
    counter: usize,
    functions: Vec<Function>,
    values: Vec<GlobalValue>,
    /// Constructor wrappers and field accessors already emitted.
    synthesized: HashSet<String>,
    /// The locals of the function being lowered that are held as list
    /// cursors (see `generate::list_cursor`), by name.
    cursors: HashMap<String, Cursor>,
    /// The function being lowered, if it has parameters that are cursors.
    own: Option<OwnFn>,
    /// Where the current module has an expression that is a `Float`. Empty
    /// when lowering was given no types.
    float_nodes: HashSet<Region>,
    /// Where it has one that is an `Int`.
    int_nodes: HashSet<Region>,
    /// For a function of the current module that takes a `Float`, whether
    /// each of its arguments is one. By where the function is: the name of a
    /// definition, or a lambda.
    float_args: HashMap<Region, Vec<bool>>,
    /// And which are Ints, if any is.
    int_args: HashMap<Region, Vec<bool>>,
    /// Whether a call of `Maybe.map` and its like is written as the `case`
    /// it is (`combinator`), for `fuse` to join to the next.
    fuse: bool,
}

/// A list held as a cursor: the locals that hold the chunk it is in, the
/// address of its first element, and the address the chunk's elements end at.
/// The two addresses are the same only for the empty list. The runtime's
/// `rt_cur_*` functions are the other half of this, and what the code
/// generator makes of a call to one of them.
#[derive(Clone)]
struct Cursor {
    n: String,
    o: String,
    e: String,
    /// There is a local of the variable's own name too, holding the list as a
    /// value. Without one, a use of the list as a value builds it there.
    value: bool,
}

/// A function with cursor parameters. It is two functions: the one that is
/// called from elsewhere, taking lists, and `inner`, taking cursors, which the
/// first calls and which is what the function calls when it calls itself.
struct OwnFn {
    own: crate::generate::list_cursor::Own,
    inner: String,
    /// `inner` takes the buffer of a loop modulo cons first.
    onto: bool,
}

fn builtin(symbol: &str, args: Vec<Expr>) -> Expr {
    Expr::CallBuiltin { symbol: symbol.to_string(), args }
}

fn local(name: &str) -> Expr {
    Expr::Local(name.to_string())
}

fn let_all(lets: Vec<(String, Expr)>, body: Expr) -> Expr {
    lets.into_iter().rev().fold(body, |body, (name, value)| Expr::Let {
        name,
        value: Box::new(value),
        body: Box::new(body),
    })
}

impl Lowerer<'_> {
    /// Where `field` is among the fields of the record the expression at
    /// `region` is, in order of name: known when the checker gave that
    /// expression a record type with no row variable.
    /// Every field of the record the expression at `region` is, in order of
    /// name, when the checker gave it a record type with no row variable.
    fn record_shape(&self, region: Region) -> Option<std::sync::Arc<[super::Name]>> {
        match self.types?.get(&region)? {
            can::Type::Record(fields, None) => {
                let mut names: Vec<super::Name> = fields.iter().map(|(name, _)| name.into()).collect();
                names.sort_by(|a, b| a.as_str().cmp(b.as_str()));
                Some(names.into())
            }
            _ => None,
        }
    }

    fn field_place(&self, region: Region, field: &Name) -> Option<u32> {
        match self.types?.get(&region)? {
            can::Type::Record(fields, None) => {
                let mut before = 0;
                let mut found = false;
                for (name, _) in fields.iter() {
                    if name == field {
                        found = true;
                    } else if name.as_str() < field.as_str() {
                        before += 1;
                    }
                }
                found.then_some(before)
            }
            _ => None,
        }
    }

    fn fresh(&mut self, suffix: &str) -> String {
        self.counter += 1;
        format!("{}${}{}", self.current_global, suffix, self.counter)
    }

    fn fresh_temp(&mut self) -> String {
        self.counter += 1;
        format!("$v{}", self.counter)
    }

    fn top_level_def(&mut self, def: &can::Def) {
        let name = global_name(&self.module.clone(), &def.name.value);
        self.current_global = name.clone();
        // What is numbered is numbered within the definition: a lambda's
        // name starts with the definition's, and a temporary is a local. So
        // a change to one definition leaves every other as it was, name for
        // name, which is what lets a native build keep the objects of the
        // code that did not change (`generate::native`'s `Plan`).
        self.counter = 0;
        match def_function(def) {
            None => {
                let body = self.expr(&def.body, &TailCtx::No, false);
                self.values.push(GlobalValue { name, body });
            }
            Some((args, body)) => {
                self.function(
                    name,
                    Vec::new(),
                    args,
                    body,
                    Some((def.name.value.clone(), SelfKind::TopLevel)),
                    def.name.region,
                );
            }
        }
    }

    /// Emit a function: captures first, then the argument patterns.
    /// When `self_ref` is given and the body tail-calls itself, the
    /// function is marked tail-recursive and those calls become `TailCall`.
    fn function(
        &mut self,
        name: String,
        captures: Vec<Name>,
        args: &[can::Pattern],
        body: &can::Expr,
        self_ref: Option<(Name, SelfKind)>,
        // Where the function is, for `float_args`.
        at: Region,
    ) {
        let floats: Vec<String> = match self.float_args.get(&at) {
            Some(which) => args
                .iter()
                .zip(which)
                .filter_map(|(arg, &float)| match &arg.value {
                    can::Pattern_::Var(name) if float => Some(name.to_string()),
                    _ => None,
                })
                .collect(),
            None => Vec::new(),
        };
        let ints: Vec<String> = match self.int_args.get(&at) {
            Some(which) => args
                .iter()
                .zip(which)
                .filter_map(|(arg, &int)| match &arg.value {
                    can::Pattern_::Var(name) if int => Some(name.to_string()),
                    _ => None,
                })
                .collect(),
            None => Vec::new(),
        };
        let num_captures = captures.len();
        let mut params: Vec<String> = captures.iter().map(|c| c.to_string()).collect();
        let mut bindings: Vec<(String, Expr)> = Vec::new();
        for arg in args {
            match &arg.value {
                can::Pattern_::Var(name) => params.push(name.to_string()),
                _ => {
                    let temp = self.fresh_temp();
                    let mut tests = Vec::new();
                    self.pattern_tests(
                        arg,
                        &Expr::Local(temp.clone()),
                        &mut tests,
                        &mut bindings,
                    );
                    // Argument patterns are irrefutable: no tests (except
                    // single-constructor matches, which produce none).
                    params.push(temp);
                }
            }
        }

        let tail_recursive = self_ref.as_ref().is_some_and(|(self_name, kind)| {
            has_self_tail_call(self_name, *kind, args.len(), body)
        });
        let onto = crate::generate::list_cursor::modulo_cons_enabled()
            && self_ref.as_ref().is_some_and(|(self_name, kind)| {
                has_cons_tail_call(self_name, *kind, args.len(), body)
            });
        // The parameters that are walked, and so are cursors.
        let positions = self_ref
            .as_ref()
            .and_then(|(self_name, kind)| {
                crate::generate::list_cursor::plan(self_name, kind.as_ref(), args, body, onto)
            })
            .map(|plan| plan.positions)
            .unwrap_or_default();
        let inner = format!("{}$loop", name);

        // A function nested in this one is lowered in the middle of it, and
        // its locals are its own.
        let outer_cursors = std::mem::take(&mut self.cursors);
        let outer_own = self.own.take();
        let mut held: Vec<(String, Expr)> = Vec::new();
        if let (false, Some((self_name, kind))) = (positions.is_empty(), self_ref.as_ref()) {
            let own = crate::generate::list_cursor::Own {
                name: self_name.clone(),
                kind: kind.as_ref(),
                arity: args.len(),
                positions: positions.clone(),
                // A call it makes to itself from the top level goes straight
                // to the function that takes cursors, wherever the call is.
                worker: matches!(kind, SelfKind::TopLevel),
                modulo_cons: onto,
            };
            for &at in &positions {
                let can::Pattern_::Var(param) = &args[at].value else { continue };
                let uses = crate::generate::list_cursor::uses(param, body, true, Some(&own));
                let cursor = Cursor {
                    n: format!("{}$n", param),
                    o: format!("{}$o", param),
                    e: format!("{}$e", param),
                    value: uses.value >= 2,
                };
                if cursor.value {
                    held.push((
                        param.to_string(),
                        builtin("rt_cur_list", vec![local(&cursor.n), local(&cursor.o)]),
                    ));
                }
                self.cursors.insert(param.to_string(), cursor);
            }
            self.own = Some(OwnFn { own, inner: inner.clone(), onto });
        }

        let tail = if tail_recursive || onto {
            let (self_name, kind) = self_ref.unwrap();
            TailCtx::Loop {
                name: self_name,
                kind,
                arity: args.len(),
                onto,
            }
        } else {
            TailCtx::No
        };

        let mut lowered = self.expr(body, &tail, true);
        for (binding_name, path) in bindings.into_iter().rev() {
            lowered = Expr::Let {
                name: binding_name,
                value: Box::new(path),
                body: Box::new(lowered),
            };
        }
        lowered = let_all(held, lowered);
        self.cursors = outer_cursors;
        self.own = outer_own;

        if !onto && positions.is_empty() {
            self.functions.push(Function {
                name,
                params,
                captures: num_captures,
                tail_recursive,
                floats,
                ints,
                body: lowered,
            });
            return;
        }
        // Two functions. The inner one takes the buffer of a loop modulo cons
        // after the captures, and three words for a parameter that is a
        // cursor. The one everyone calls starts it: no buffer yet, and each
        // cursor at the head of its list.
        let mut inner_params = params[..num_captures].to_vec();
        let mut handed_on: Vec<Expr> = params[..num_captures].iter().map(|p| local(p)).collect();
        let mut starts: Vec<(String, Expr)> = Vec::new();
        if onto {
            inner_params.push(BUF.to_string());
            handed_on.push(Expr::Unit);
        }
        for (at, param) in params[num_captures..].iter().enumerate() {
            if positions.contains(&at) {
                for part in ["n", "o", "e"] {
                    inner_params.push(format!("{}${}", param, part));
                }
                handed_on.extend(self.cursor_over(local(param), &mut starts));
            } else {
                inner_params.push(param.clone());
                handed_on.push(local(param));
            }
        }
        self.functions.push(Function {
            name: inner.clone(),
            params: inner_params,
            captures: num_captures,
            tail_recursive: tail_recursive || onto,
            floats,
            ints,
            body: lowered,
        });
        self.functions.push(Function {
            name,
            params,
            captures: num_captures,
            tail_recursive: false,
            // It only hands them on.
            floats: Vec::new(),
            ints: Vec::new(),
            body: let_all(starts, Expr::CallDirect { function: inner, args: handed_on }),
        });
    }

    // LIST CURSORS

    /// A local variable, as a value. One that is held only as a cursor is
    /// made into the list it stands for here: the view that walking it did
    /// not build.
    fn local_value(&self, name: &str) -> Expr {
        match self.cursors.get(name) {
            Some(cursor) if !cursor.value => {
                builtin("rt_cur_list", vec![local(&cursor.n), local(&cursor.o)])
            }
            _ => local(name),
        }
    }

    /// The three words of a cursor at the head of the list `value`, which is
    /// first named by one of `lets`.
    fn cursor_over(&mut self, value: Expr, lets: &mut Vec<(String, Expr)>) -> [Expr; 3] {
        let chunk = self.fresh_temp();
        lets.push((chunk.clone(), builtin("rt_cur_norm", vec![value])));
        [
            local(&chunk),
            builtin("rt_cur_off", vec![local(&chunk)]),
            builtin("rt_cur_end", vec![local(&chunk)]),
        ]
    }

    /// The arguments of a call the function makes to itself, as its inner
    /// function takes them: a cursor where a parameter is one. `lets` are to
    /// go around the call.
    fn own_args(&mut self, args: &[can::Expr], lets: &mut Vec<(String, Expr)>) -> Vec<Expr> {
        let positions =
            self.own.as_ref().map(|own| own.own.positions.clone()).unwrap_or_default();
        let mut out = Vec::with_capacity(args.len() + 2 * positions.len());
        for (at, arg) in args.iter().enumerate() {
            if !positions.contains(&at) {
                out.push(self.expr(arg, &TailCtx::No, false));
                continue;
            }
            let held = match &arg.value {
                can::Expr_::VarLocal(name) => self.cursors.get(name.as_str()).cloned(),
                _ => None,
            };
            match held {
                Some(cursor) => {
                    out.extend([local(&cursor.n), local(&cursor.o), local(&cursor.e)])
                }
                None => {
                    let value = self.expr(arg, &TailCtx::No, false);
                    out.extend(self.cursor_over(value, lets));
                }
            }
        }
        out
    }

    /// The cursor one element on from `cursor`, named by tests of the branch.
    /// Within a chunk that is an add; at the end of one, the next chunk.
    fn cursor_step(&mut self, cursor: &Cursor, tests: &mut Vec<(Expr, Test)>) -> Cursor {
        let (plus, n, o, e) =
            (self.fresh_temp(), self.fresh_temp(), self.fresh_temp(), self.fresh_temp());
        let at_end = |then: Expr, otherwise: Expr| Expr::IfSame {
            left: Box::new(local(&plus)),
            right: Box::new(local(&cursor.e)),
            then: Box::new(then),
            otherwise: Box::new(otherwise),
        };
        tests.push((Expr::WordAdd(Box::new(local(&cursor.o)), 8), Test::Bind(plus.clone())));
        tests.push((
            at_end(builtin("rt_cur_next", vec![local(&cursor.n)]), local(&cursor.n)),
            Test::Bind(n.clone()),
        ));
        tests.push((
            at_end(builtin("rt_cur_off", vec![local(&n)]), local(&plus)),
            Test::Bind(o.clone()),
        ));
        tests.push((
            at_end(builtin("rt_cur_end", vec![local(&n)]), local(&cursor.e)),
            Test::Bind(e.clone()),
        ));
        Cursor { n, o, e, value: false }
    }

    /// Whether the branch `body` uses `name`, a list its pattern binds, at all.
    fn cursor_used(&self, name: &Name, body: &can::Expr, tail: bool) -> bool {
        let own = self.own.as_ref().map(|own| &own.own);
        let uses = crate::generate::list_cursor::uses(name, body, tail, own);
        uses.cursor > 0 || uses.value > 0
    }

    /// The tests and bindings for matching `pattern` against a list held as
    /// `cursor`. A name the pattern gives the list, or a tail of it, is a
    /// cursor in `body`; `bound` records what the name was before, to be put
    /// back after the branch.
    #[allow(clippy::too_many_arguments)]
    fn cursor_tests(
        &mut self,
        pattern: &can::Pattern,
        cursor: &Cursor,
        body: &can::Expr,
        tail: bool,
        tests: &mut Vec<(Expr, Test)>,
        bindings: &mut Vec<(String, Expr)>,
        bound: &mut Vec<(String, Option<Cursor>)>,
    ) {
        use can::Pattern_::*;
        let mut name_it = |lowerer: &mut Self, name: &Name, bindings: &mut Vec<(String, Expr)>| {
            let own = lowerer.own.as_ref().map(|own| &own.own);
            let uses = crate::generate::list_cursor::uses(name, body, tail, own);
            // Wanted as a value more than once: build it once, on the way in.
            let value = uses.value >= 2;
            if value {
                bindings.push((
                    name.to_string(),
                    builtin("rt_cur_list", vec![local(&cursor.n), local(&cursor.o)]),
                ));
            }
            let named = Cursor { value, ..cursor.clone() };
            bound.push((name.to_string(), lowerer.cursors.insert(name.to_string(), named)));
        };
        match &pattern.value {
            Anything => {}
            Var(name) => name_it(self, name, bindings),
            Alias(inner, name) => {
                name_it(self, &name.value, bindings);
                self.cursor_tests(inner, cursor, body, tail, tests, bindings, bound);
            }
            Cons(head, rest) => {
                tests.push((local(&cursor.o), Test::Differs(cursor.e.clone())));
                self.cursor_head(head, cursor, tests, bindings);
                let wanted = match &rest.value {
                    Anything => false,
                    Var(name) => self.cursor_used(name, body, tail),
                    _ => true,
                };
                if wanted {
                    let next = self.cursor_step(cursor, tests);
                    self.cursor_tests(rest, &next, body, tail, tests, bindings, bound);
                }
            }
            List(items) => {
                let mut at = cursor.clone();
                for item in items {
                    tests.push((local(&at.o), Test::Differs(at.e.clone())));
                    self.cursor_head(item, &at, tests, bindings);
                    at = self.cursor_step(&at, tests);
                }
                tests.push((local(&at.o), Test::Same(at.e.clone())));
            }
            // No other pattern matches a list.
            Unit | Record(_) | Tuple(..) | Ctor(..) | Chr(_) | Str(_) | Int(_) => {
                let value = builtin("rt_cur_list", vec![local(&cursor.n), local(&cursor.o)]);
                self.pattern_tests(pattern, &value, tests, bindings);
            }
        }
    }

    /// Match `pattern` against the element `cursor` is at.
    fn cursor_head(
        &mut self,
        pattern: &can::Pattern,
        cursor: &Cursor,
        tests: &mut Vec<(Expr, Test)>,
        bindings: &mut Vec<(String, Expr)>,
    ) {
        let head = builtin("rt_cur_head", vec![local(&cursor.n), local(&cursor.o)]);
        match &pattern.value {
            can::Pattern_::Anything => {}
            can::Pattern_::Var(_) => self.pattern_tests(pattern, &head, tests, bindings),
            // Looked into more than once: fetched once.
            _ => {
                let element = self.fresh_temp();
                tests.push((head, Test::Bind(element.clone())));
                self.pattern_tests(pattern, &local(&element), tests, bindings);
            }
        }
    }

    /// A `case` that takes apart a list held as a cursor.
    fn cursor_case(
        &mut self,
        cursor: &Cursor,
        branches: &[(can::Pattern, can::Expr)],
        tail: &TailCtx,
        is_tail: bool,
    ) -> Expr {
        let in_loop = is_tail && matches!(tail, TailCtx::Loop { .. });
        let mut lowered: Vec<Branch> = Vec::new();
        let mut exhaustive = false;
        for (pattern, body) in branches {
            let mut tests = Vec::new();
            let mut bindings = Vec::new();
            let mut bound = Vec::new();
            self.cursor_tests(pattern, cursor, body, in_loop, &mut tests, &mut bindings, &mut bound);
            let body = self.expr(body, tail, is_tail);
            for (name, before) in bound.into_iter().rev() {
                match before {
                    Some(before) => self.cursors.insert(name, before),
                    None => self.cursors.remove(&name),
                };
            }
            let catch_all = tests.iter().all(|(_, test)| matches!(test, Test::Bind(_)));
            lowered.push(Branch { tests, bindings, body });
            if catch_all {
                exhaustive = true;
                break;
            }
        }
        if !exhaustive {
            lowered.push(Branch {
                tests: Vec::new(),
                bindings: Vec::new(),
                body: Expr::Crash(
                    "missing case branch (exhaustiveness checking should have caught this)"
                        .to_string(),
                ),
            });
        }
        Expr::Case {
            scrutinee: Box::new(Expr::Unit),
            temp: self.fresh_temp(),
            branches: lowered,
        }
    }

    // EXPRESSIONS
    //
    // `is_tail` tracks whether the expression sits in tail position of the
    // function being lowered; only there may self-calls become `TailCall`.

    fn expr(&mut self, expr: &can::Expr, tail: &TailCtx, is_tail: bool) -> Expr {
        use can::Expr_::*;
        if let (true, TailCtx::Loop { name, kind, arity, onto: true }) = (is_tail, tail) {
            match &expr.value {
                // These pass tail position on, or are the jump itself.
                If(..) | Let(..) | Case(..) => {}
                Call(func, args) if is_self_ref(func, name, *kind) && args.len() == *arity => {}
                _ => {
                    let onto_self = crate::generate::list_cursor::cons_onto_self(
                        expr,
                        name,
                        kind.as_ref(),
                        *arity,
                    );
                    return match onto_self {
                        // The elements go on the end of the buffer, in the
                        // order they would have been worked out in, and the
                        // function goes round again.
                        Some((heads, args)) => {
                            let mut buf = Expr::Local(BUF.to_string());
                            for head in heads {
                                buf = Expr::CallBuiltin {
                                    symbol: "rt_listbuf_push".to_string(),
                                    args: vec![buf, self.expr(head, &TailCtx::No, false)],
                                };
                            }
                            let mut lets = Vec::new();
                            let mut all = vec![buf];
                            all.extend(self.own_args(args, &mut lets));
                            let_all(lets, Expr::TailCall { args: all })
                        }
                        // Anything else is where the list ends.
                        None => Expr::CallBuiltin {
                            symbol: "rt_listbuf_done".to_string(),
                            args: vec![
                                Expr::Local(BUF.to_string()),
                                self.expr(expr, &TailCtx::No, false),
                            ],
                        },
                    };
                }
            }
        }
        match &expr.value {
            Chr(c) => Expr::Chr(*c),
            Str(s) => Expr::Str(s.clone()),
            // A number written without a point where a Float is wanted is
            // that Float: read as one it is then the common case, a Float
            // that is its own word, and not an Int to be converted each time.
            Int(n) if self.float_nodes.contains(&expr.region) => Expr::Float(*n as f64),
            Int(n) => Expr::Int(*n),
            Float(f) => Expr::Float(*f),
            Unit => Expr::Unit,
            // GLSL shaders target WebGL, which the native backend has no
            // runtime for; they are only reachable through the JS backend.
            Shader(_) => Expr::Crash("GLSL shaders are not supported by the native backend".to_string()),
            VarLocal(name) => self.local_value(name.as_str()),
            VarTopLevel(name) => self.global_ref(&self.module.clone(), name),
            VarForeign(module, name) => {
                if self.arities.contains_key(&(module.clone(), name.clone())) {
                    self.global_ref(module, name)
                } else {
                    Expr::Foreign {
                        module: module.clone().into(),
                        name: name.clone().into(),
                    }
                }
            }
            VarCtor(home, _union, ctor) => self.ctor_value(home, ctor),
            List(items) => Expr::List(self.exprs(items)),
            Negate(inner) => Expr::Prim {
                op: PrimOp::Neg,
                args: vec![self.expr(inner, &TailCtx::No, false)],
                float: self.float_nodes.contains(&inner.region),
                int: self.int_nodes.contains(&inner.region),
            },
            // `a || f x`, with the call the function calling itself: if `a`
            // settles it there is the answer, and otherwise what is left is
            // the call, a jump. Likewise `&&`.
            Binop(op, _, _, left, right)
                if is_tail
                    && matches!(op.as_str(), "||" | "&&")
                    && matches!(tail, TailCtx::Loop { name, kind, arity, .. }
                        if has_self_tail_call(name, *kind, *arity, right)) =>
            {
                let left = self.expr(left, &TailCtx::No, false);
                let right = self.expr(right, tail, true);
                if op.as_str() == "||" {
                    Expr::If { branches: vec![(left, Expr::Bool(true))], otherwise: Box::new(right) }
                } else {
                    Expr::If { branches: vec![(left, right)], otherwise: Box::new(Expr::Bool(false)) }
                }
            }
            Binop(op, home, function, left, right) => {
                self.binop(op, home, function, left, right)
            }
            Lambda(args, body) => {
                let name = self.fresh("lam");
                self.lift_with(name, args, body, None, expr.region)
            }
            Call(func, args) => self.call(func, args, tail, is_tail),
            If(branches, otherwise) => Expr::If {
                branches: branches
                    .iter()
                    .map(|(condition, branch)| {
                        (
                            self.expr(condition, &TailCtx::No, false),
                            self.expr(branch, tail, is_tail),
                        )
                    })
                    .collect(),
                otherwise: Box::new(self.expr(otherwise, tail, is_tail)),
            },
            Let(decls, body) => self.let_expr(decls, body, tail, is_tail),
            Case(scrutinee, branches) => self.case(scrutinee, branches, tail, is_tail),
            Accessor(field) => self.accessor(field),
            Access(record, field) => Expr::Access {
                record: Box::new(self.expr(record, &TailCtx::No, false)),
                field: field.value.clone().into(),
                at: self.field_place(record.region, &field.value),
                shape: self.record_shape(record.region),
            },
            Update(record, fields) => Expr::Update {
                record: Box::new(self.expr(record, &TailCtx::No, false)),
                at: fields
                    .iter()
                    .map(|(name, _)| self.field_place(record.region, &name.value))
                    .collect(),
                shape: self.record_shape(record.region),
                fields: self.fields(fields),
            },
            Record(fields) => Expr::Record(self.fields(fields)),
            Tuple(a, b, rest) => {
                let mut items = vec![
                    self.expr(a, &TailCtx::No, false),
                    self.expr(b, &TailCtx::No, false),
                ];
                if let Some(c) = rest.first() {
                    items.push(self.expr(c, &TailCtx::No, false));
                }
                Expr::Tuple(items)
            }
        }
    }

    fn exprs(&mut self, exprs: &[can::Expr]) -> Vec<Expr> {
        exprs
            .iter()
            .map(|e| self.expr(e, &TailCtx::No, false))
            .collect()
    }

    fn fields(&mut self, fields: &[(crate::reporting::Located<Name>, can::Expr)]) -> Vec<(super::Name, Expr)> {
        fields
            .iter()
            .map(|(name, value)| ((&name.value).into(), self.expr(value, &TailCtx::No, false)))
            .collect()
    }

    /// Reference a user-defined top-level: values directly, functions as
    /// capture-free closures.
    fn global_ref(&mut self, module: &Name, name: &Name) -> Expr {
        let global = global_name(module, name);
        let arity = self.arities[&(module.clone(), name.clone())];
        if let Some(literal) = self.constants.get(&(module.clone(), name.clone())) {
            return literal.clone();
        }
        if arity == 0 {
            Expr::GlobalValue(global)
        } else {
            Expr::Closure {
                function: global,
                captures: Vec::new(),
            }
        }
    }

    /// A constructor used as a value.
    fn ctor_value(&mut self, home: &Name, ctor: &can::Ctor) -> Expr {
        match (home.as_str(), ctor.name.as_str()) {
            ("Basics", "True") => return Expr::Bool(true),
            ("Basics", "False") => return Expr::Bool(false),
            _ => {}
        }
        if ctor.arity == 0 {
            return Expr::Ctor {
                name: ctor.name.clone().into(),
                index: ctor.index,
                args: Vec::new(),
            };
        }
        let wrapper = self.ctor_wrapper(home, ctor);
        Expr::Closure {
            function: wrapper,
            captures: Vec::new(),
        }
    }

    /// Synthesize (once) a function that builds the constructor, so an
    /// unsaturated constructor is an ordinary closure.
    fn ctor_wrapper(&mut self, home: &Name, ctor: &can::Ctor) -> String {
        let name = format!("{}${}", mangle_module(home), ctor.name);
        if self.synthesized.insert(name.clone()) {
            let params: Vec<String> = (0..ctor.arity).map(|i| format!("a{}", i)).collect();
            self.functions.push(Function {
                name: name.clone(),
                params: params.clone(),
                captures: 0,
                tail_recursive: false,
                floats: Vec::new(),
                ints: Vec::new(),
                body: Expr::Ctor {
                    name: ctor.name.clone().into(),
                    index: ctor.index,
                    args: params.into_iter().map(Expr::Local).collect(),
                },
            });
        }
        name
    }

    /// Synthesize (once) `\r -> r.field` for a bare `.field` accessor.
    fn accessor(&mut self, field: &Name) -> Expr {
        let name = format!("$accessor${}", field);
        if self.synthesized.insert(name.clone()) {
            self.functions.push(Function {
                name: name.clone(),
                params: vec!["r".to_string()],
                captures: 0,
                tail_recursive: false,
                floats: Vec::new(),
                ints: Vec::new(),
                body: Expr::Access {
                    record: Box::new(Expr::Local("r".to_string())),
                    field: field.clone().into(),
                    at: None,
                    shape: None,
                },
            });
        }
        Expr::Closure {
            function: name,
            captures: Vec::new(),
        }
    }

    // CALLS

    fn call(
        &mut self,
        func: &can::Expr,
        args: &[can::Expr],
        tail: &TailCtx,
        is_tail: bool,
    ) -> Expr {
        if is_tail {
            if let TailCtx::Loop { name, kind, arity, onto } = tail {
                if is_self_ref(func, name, *kind) && args.len() == *arity {
                    // Round again, with the buffer (if there is one) as it is.
                    let mut lets = Vec::new();
                    let mut all = Vec::with_capacity(args.len() + 1);
                    if *onto {
                        all.push(Expr::Local(BUF.to_string()));
                    }
                    all.extend(self.own_args(args, &mut lets));
                    return let_all(lets, Expr::TailCall { args: all });
                }
            }
        }
        // A call the function makes to itself from anywhere else: straight to
        // the function that takes its lists as cursors, with no buffer yet.
        let to_inner = self.own.as_ref().and_then(|own| {
            let itself = matches!(own.own.kind, crate::generate::list_cursor::SelfRef::TopLevel)
                && is_self_ref(func, &own.own.name, SelfKind::TopLevel)
                && args.len() == own.own.arity;
            itself.then(|| (own.inner.clone(), own.onto))
        });
        if let Some((inner, onto)) = to_inner {
            let mut lets = Vec::new();
            let mut all = Vec::with_capacity(args.len() + 1);
            if onto {
                all.push(Expr::Unit);
            }
            all.extend(self.own_args(args, &mut lets));
            return let_all(lets, Expr::CallDirect { function: inner, args: all });
        }

        use can::Expr_::*;
        match &func.value {
            VarCtor(home, _union, ctor) if args.len() == ctor.arity as usize => Expr::Ctor {
                name: ctor.name.clone().into(),
                index: ctor.index,
                args: self.exprs(args),
            },
            VarCtor(home, _union, ctor) => {
                // Under-applied constructor: apply through its wrapper.
                let wrapper = self.ctor_wrapper(home, ctor);
                Expr::CallClosure {
                    function: Box::new(Expr::Closure {
                        function: wrapper,
                        captures: Vec::new(),
                    }),
                    args: self.exprs(args),
                }
            }
            VarTopLevel(name) => {
                let module = self.module.clone();
                self.known_call(&module, name, args)
            }
            VarForeign(module, name)
                if self.arities.contains_key(&(module.clone(), name.clone())) =>
            {
                let module = module.clone();
                self.known_call(&module, name, args)
            }
            // `Maybe.map f m` and its like, with all their arguments: the
            // `case` each is, which says what it does with `m` where the call
            // of a function of the runtime's said nothing.
            VarForeign(module, name)
                if self.fuse && combinator_arity(module.as_str(), name.as_str()) == Some(args.len()) =>
            {
                self.combinator(module.as_str(), name.as_str(), args)
            }
            // A built-in kernel function called saturated: emit a direct
            // call to its exported symbol instead of the closure/apply path.
            VarForeign(module, name)
                if direct_builtin(module, name) == Some(args.len()) =>
            {
                Expr::CallBuiltin {
                    symbol: format!("rtb${}${}", module, name),
                    args: self.exprs(args),
                }
            }
            // Any other kernel function given all its arguments: a call of the
            // function, not of the closure that stands for it as a value.
            VarForeign(module, name) if kernel_arity(module, name) == Some(args.len()) => {
                Expr::CallBuiltin {
                    symbol: format!("rtk{}", foreign_symbol(module, name)),
                    args: self.exprs(args),
                }
            }
            _ => Expr::CallClosure {
                function: Box::new(self.expr(func, &TailCtx::No, false)),
                args: self.exprs(args),
            },
        }
    }

    /// Call a user-defined top-level function: direct when saturated,
    /// through generic apply when partially or over-applied.
    fn known_call(&mut self, module: &Name, name: &Name, args: &[can::Expr]) -> Expr {
        let global = global_name(module, name);
        let arity = self.arities[&(module.clone(), name.clone())];
        let lowered = self.exprs(args);
        if arity == 0 {
            // A top-level value of function type.
            return Expr::CallClosure {
                function: Box::new(Expr::GlobalValue(global)),
                args: lowered,
            };
        }
        match lowered.len().cmp(&arity) {
            std::cmp::Ordering::Equal => Expr::CallDirect {
                function: global,
                args: lowered,
            },
            std::cmp::Ordering::Less => Expr::CallClosure {
                function: Box::new(Expr::Closure {
                    function: global,
                    captures: Vec::new(),
                }),
                args: lowered,
            },
            std::cmp::Ordering::Greater => {
                let (direct, rest) = lowered.split_at(arity);
                Expr::CallClosure {
                    function: Box::new(Expr::CallDirect {
                        function: global,
                        args: direct.to_vec(),
                    }),
                    args: rest.to_vec(),
                }
            }
        }
    }

    // COMBINATORS

    /// `Maybe.map f m`, and the other functions `combinator_arity` knows, as
    /// what elm/core defines each to be: a `case` on `m`, with `f` called
    /// (or, a lambda, written out) in a branch of it.
    ///
    /// What the arguments are is worked out in the order they are written,
    /// and all of it, as for any call: a default that is not a name or a
    /// literal is named before the `case`, and so is a function that has to
    /// be worked out.
    fn combinator(&mut self, module: &str, name: &str, args: &[can::Expr]) -> Expr {
        let ctors = if module == "Maybe" { [JUST, NOTHING] } else { [OK, ERR] };
        let result = module == "Result";
        let mut lets: Vec<(String, Expr)> = Vec::new();
        let body = match (module, name) {
            (_, "withDefault") => {
                let default = self.expr(&args[0], &TailCtx::No, false);
                let default = self.named(default, &mut lets);
                let subject = self.expr(&args[1], &TailCtx::No, false);
                self.either(subject, ctors, |_, arg, _| arg, |_, _, _| default)
            }
            (_, "map") => {
                let f = self.callee(&args[0], 1, &mut lets);
                let subject = self.expr(&args[1], &TailCtx::No, false);
                self.either(
                    subject,
                    ctors,
                    |this, arg, _| ctor(ctors[0], vec![this.apply(f, vec![arg])]),
                    |_, _, whole| if result { whole } else { ctor(NOTHING, Vec::new()) },
                )
            }
            (_, "andThen") => {
                let f = self.callee(&args[0], 1, &mut lets);
                let subject = self.expr(&args[1], &TailCtx::No, false);
                self.either(
                    subject,
                    ctors,
                    |this, arg, _| this.apply(f, vec![arg]),
                    |_, _, whole| if result { whole } else { ctor(NOTHING, Vec::new()) },
                )
            }
            ("Result", "mapError") => {
                let f = self.callee(&args[0], 1, &mut lets);
                let subject = self.expr(&args[1], &TailCtx::No, false);
                self.either(
                    subject,
                    ctors,
                    |_, _, whole| whole,
                    |this, arg, _| ctor(ERR, vec![this.apply(f, vec![arg])]),
                )
            }
            ("Result", "toMaybe") => {
                let subject = self.expr(&args[0], &TailCtx::No, false);
                self.either(
                    subject,
                    ctors,
                    |_, arg, _| ctor(JUST, vec![arg]),
                    |_, _, _| ctor(NOTHING, Vec::new()),
                )
            }
            ("Result", "fromMaybe") => {
                let error = self.expr(&args[0], &TailCtx::No, false);
                let error = self.named(error, &mut lets);
                let subject = self.expr(&args[1], &TailCtx::No, false);
                self.either(
                    subject,
                    [JUST, NOTHING],
                    |_, arg, _| ctor(OK, vec![arg]),
                    |_, _, _| ctor(ERR, vec![error]),
                )
            }
            (_, "map2" | "map3" | "map4" | "map5") => {
                let f = self.callee(&args[0], args.len() - 1, &mut lets);
                let mut subjects = self.exprs(&args[1..]);
                // A later one is worked out whatever an earlier one is, so
                // it cannot wait in a branch unless it gives nothing away by
                // not being worked out.
                if !subjects[1..].iter().all(super::fuse::total) {
                    subjects = subjects.into_iter().map(|subject| self.named(subject, &mut lets)).collect();
                }
                self.every(subjects.into_iter(), Vec::new(), f, ctors, result)
            }
            ("Tuple", "pair") => Expr::Tuple(self.exprs(args)),
            ("Tuple", "first" | "second") => {
                let subject = self.expr(&args[0], &TailCtx::No, false);
                let at = if name == "first" { 0 } else { 1 };
                self.whole(subject, |_, pair| item(&pair, at))
            }
            ("Tuple", "mapFirst" | "mapSecond") => {
                let f = self.callee(&args[0], 1, &mut lets);
                let subject = self.expr(&args[1], &TailCtx::No, false);
                let at = if name == "mapFirst" { 0 } else { 1 };
                self.whole(subject, |this, pair| {
                    let mapped = this.apply(f, vec![item(&pair, at)]);
                    let kept = item(&pair, 1 - at);
                    Expr::Tuple(if at == 0 { vec![mapped, kept] } else { vec![kept, mapped] })
                })
            }
            ("Tuple", "mapBoth") => {
                let f = self.callee(&args[0], 1, &mut lets);
                let g = self.callee(&args[1], 1, &mut lets);
                let subject = self.expr(&args[2], &TailCtx::No, false);
                self.whole(subject, |this, pair| {
                    let first = this.apply(f, vec![item(&pair, 0)]);
                    let second = this.apply(g, vec![item(&pair, 1)]);
                    Expr::Tuple(vec![first, second])
                })
            }
            _ => unreachable!("combinator_arity knows {module}.{name}"),
        };
        let_all(lets, body)
    }

    /// `f >> g`, `g << f` and longer chains of them as the one function each
    /// is: `adder 1 >> scale 2 5` is `\x -> scale 2 5 (adder 1 x)`, with both
    /// called by name. The runtime's `composeR f g` is a function value that
    /// holds two function values and calls each through the general call,
    /// and `adder 1` and `scale 2 5` were values made for it to hold.
    ///
    /// What is joined is worked out here, once, and in the order written, as
    /// the arguments of `composeR` were: an argument that is not a name or a
    /// literal, and a function that is not known, are named by a `let` in
    /// front and the function made here holds them. A lambda is among those:
    /// it is made as the value it is, and called as one.
    fn joined(&mut self, op: &Name, left: &can::Expr, right: &can::Expr) -> Expr {
        // The functions joined as they are written, and in which order they
        // are called.
        fn chain<'e>(op: &Name, left: &'e can::Expr, right: &'e can::Expr, written: &mut Vec<&'e can::Expr>) -> Vec<usize> {
            let mut side = |expr: &'e can::Expr, written: &mut Vec<&'e can::Expr>| match &expr.value {
                can::Expr_::Binop(op, home, _, left, right)
                    if matches!(op.as_str(), ">>" | "<<") && home.as_str() == "Basics" =>
                {
                    chain(op, left, right, written)
                }
                _ => {
                    written.push(expr);
                    vec![written.len() - 1]
                }
            };
            let mut first = side(left, written);
            let mut second = side(right, written);
            if op.as_str() == ">>" {
                first.append(&mut second);
                first
            } else {
                second.append(&mut first);
                second
            }
        }
        let mut written = Vec::new();
        let order = chain(op, left, right, &mut written);
        let mut lets: Vec<(String, Expr)> = Vec::new();
        let mut callees: Vec<Option<Callee>> = written
            .iter()
            .map(|function| {
                Some(match &function.value {
                    can::Expr_::Lambda(..) => {
                        let value = self.expr(function, &TailCtx::No, false);
                        Callee::Value(self.named(value, &mut lets))
                    }
                    _ => self.callee(function, 1, &mut lets),
                })
            })
            .collect();
        let param = self.fresh_temp();
        let mut body = local(&param);
        for at in order {
            let callee = callees[at].take().expect("each function is called once");
            body = self.apply(callee, vec![body]);
        }
        // Everything in the body is a call of what `callee` gave on what
        // `named` gave: the locals in it are named outside it, and held.
        fn held(expr: &Expr, param: &str, out: &mut Vec<String>) {
            if let Expr::Local(name) = expr {
                if name != param && !out.contains(name) {
                    out.push(name.clone());
                }
            }
            for child in expr.children() {
                held(child, param, out);
            }
        }
        let mut captures: Vec<String> = Vec::new();
        held(&body, &param, &mut captures);
        let name = self.fresh("join");
        let mut params = captures.clone();
        params.push(param);
        self.functions.push(Function {
            name: name.clone(),
            params,
            captures: captures.len(),
            tail_recursive: false,
            floats: Vec::new(),
            ints: Vec::new(),
            body,
        });
        let function = Expr::Closure { function: name, captures: captures.iter().map(|name| local(name)).collect() };
        let_all(lets, function)
    }

    /// `value` as something that can be written where it is wanted: itself
    /// when working it out is nothing, and otherwise a local that one of
    /// `lets` names it by.
    fn named(&mut self, value: Expr, lets: &mut Vec<(String, Expr)>) -> Expr {
        match value {
            Expr::Bool(_)
            | Expr::Int(_)
            | Expr::Float(_)
            | Expr::Chr(_)
            | Expr::Str(_)
            | Expr::Unit
            | Expr::Local(_) => value,
            Expr::Ctor { ref args, .. } | Expr::Closure { captures: ref args, .. } if args.is_empty() => value,
            other => {
                let temp = self.fresh_temp();
                lets.push((temp.clone(), other));
                Expr::Local(temp)
            }
        }
    }

    /// How the function `f` is called with `n` arguments. Whatever of it has
    /// to be worked out first (the function, if it is not one that is known;
    /// the arguments it has been given already) is named by `lets`.
    fn callee<'a>(&mut self, f: &'a can::Expr, n: usize, lets: &mut Vec<(String, Expr)>) -> Callee<'a> {
        use can::Expr_::*;
        match &f.value {
            Lambda(params, body) if params.len() == n => return Callee::Lambda(params, body),
            VarCtor(_, _, ctor) if ctor.arity as usize == n => {
                return Callee::Ctor(ctor.name.clone().into(), ctor.index);
            }
            VarTopLevel(_) | VarForeign(..) => {
                if let Some(known) = self.known_function(f, n) {
                    return known;
                }
            }
            // `Maybe.andThen (parse options)`: the call `parse options x`.
            Call(g, given) => {
                if let Some(known) = self.known_function(g, given.len() + n) {
                    let given: Vec<Expr> = given
                        .iter()
                        .map(|arg| {
                            let arg = self.expr(arg, &TailCtx::No, false);
                            self.named(arg, lets)
                        })
                        .collect();
                    return match known {
                        Callee::Direct(function, _) => Callee::Direct(function, given),
                        Callee::Builtin(symbol, _) => Callee::Builtin(symbol, given),
                        Callee::Prim(op) => Callee::PrimOf(op, given),
                        other => other,
                    };
                }
            }
            _ => {}
        }
        let value = self.expr(f, &TailCtx::No, false);
        Callee::Value(self.named(value, lets))
    }

    /// The function `f` names, if a call of it with `n` arguments is a call
    /// of a function that is known.
    fn known_function<'a>(&mut self, f: &can::Expr, n: usize) -> Option<Callee<'a>> {
        let (module, name) = match &f.value {
            can::Expr_::VarTopLevel(name) => (self.module.clone(), name),
            can::Expr_::VarForeign(module, name) => (module.clone(), name),
            _ => return None,
        };
        if let Some(&arity) = self.arities.get(&(module.clone(), name.clone())) {
            return (arity == n && n > 0).then(|| Callee::Direct(global_name(&module, name), Vec::new()));
        }
        if !matches!(f.value, can::Expr_::VarForeign(..)) {
            return None;
        }
        if n == 2 && module.as_str() == "Basics" {
            let op = match name.as_str() {
                "add" => Some(PrimOp::Add),
                "sub" => Some(PrimOp::Sub),
                "mul" => Some(PrimOp::Mul),
                _ => None,
            };
            if let Some(op) = op {
                return Some(Callee::Prim(op));
            }
        }
        if direct_builtin(&module, name) == Some(n) {
            return Some(Callee::Builtin(format!("rtb${}${}", module, name), Vec::new()));
        }
        if kernel_arity(&module, name) == Some(n) {
            return Some(Callee::Builtin(format!("rtk{}", foreign_symbol(&module, name)), Vec::new()));
        }
        None
    }

    /// The call of `callee` with `args`, which are all it takes.
    fn apply(&mut self, callee: Callee, mut args: Vec<Expr>) -> Expr {
        match callee {
            // The lambda's body, with its parameters as names for the
            // arguments: no function is made, and none is called.
            Callee::Lambda(params, body) => {
                let mut lets: Vec<(String, Expr)> = Vec::new();
                for (param, arg) in params.iter().zip(args) {
                    match &param.value {
                        can::Pattern_::Var(name) => lets.push((name.to_string(), arg)),
                        can::Pattern_::Anything => {}
                        _ => {
                            let temp = self.fresh_temp();
                            lets.push((temp.clone(), arg));
                            // A parameter's pattern is one that cannot fail.
                            let mut tests = Vec::new();
                            self.pattern_tests(param, &Expr::Local(temp), &mut tests, &mut lets);
                        }
                    }
                }
                let body = self.expr(body, &TailCtx::No, false);
                let_all(lets, body)
            }
            Callee::Direct(function, mut given) => {
                given.append(&mut args);
                Expr::CallDirect { function, args: given }
            }
            Callee::Builtin(symbol, mut given) => {
                given.append(&mut args);
                Expr::CallBuiltin { symbol, args: given }
            }
            Callee::Prim(op) => Expr::Prim { op, args, float: false, int: false },
            Callee::PrimOf(op, mut given) => {
                given.append(&mut args);
                Expr::Prim { op, args: given, float: false, int: false }
            }
            Callee::Ctor(name, index) => Expr::Ctor { name, index, args },
            Callee::Value(function) => Expr::CallClosure { function: Box::new(function), args },
        }
    }

    /// `case subject of A x -> first; B y -> second`, for the two
    /// constructors of a `Maybe` or a `Result`. Each branch is made from the
    /// argument of its constructor and from the subject itself, as it is
    /// named in the `case`.
    fn either(
        &mut self,
        subject: Expr,
        ctors: [(&str, u32); 2],
        first: impl FnOnce(&mut Self, Expr, Expr) -> Expr,
        second: impl FnOnce(&mut Self, Expr, Expr) -> Expr,
    ) -> Expr {
        let temp = self.fresh_temp();
        let whole = Expr::Local(temp.clone());
        let arg = Expr::GetField { of: Box::new(whole.clone()), step: Step::CtorArg(0) };
        let test = |(name, index): (&str, u32)| {
            vec![(whole.clone(), Test::IsCtor { name: name.into(), index })]
        };
        let branches = vec![
            Branch { tests: test(ctors[0]), bindings: Vec::new(), body: first(self, arg.clone(), whole.clone()) },
            Branch { tests: test(ctors[1]), bindings: Vec::new(), body: second(self, arg, whole.clone()) },
            Branch {
                tests: Vec::new(),
                bindings: Vec::new(),
                body: Expr::Crash("a Maybe or a Result that is neither of the two it can be".to_string()),
            },
        ];
        Expr::Case { scrutinee: Box::new(subject), temp, branches }
    }

    /// `f a b ...` in the first constructor if every one of `subjects` is of
    /// the first, `a`, `b` and so on being what they hold; and otherwise the
    /// first of them that is not (a `Result`), or `Nothing`.
    fn every(
        &mut self,
        mut subjects: std::vec::IntoIter<Expr>,
        mut held: Vec<Expr>,
        f: Callee,
        ctors: [(&str, u32); 2],
        result: bool,
    ) -> Expr {
        match subjects.next() {
            None => ctor(ctors[0], vec![self.apply(f, held)]),
            Some(subject) => self.either(
                subject,
                ctors,
                |this, arg, _| {
                    held.push(arg);
                    this.every(subjects, held, f, ctors, result)
                },
                |_, _, whole| if result { whole } else { ctor(NOTHING, Vec::new()) },
            ),
        }
    }

    /// `body`, made from a name for `subject`.
    fn whole(&mut self, subject: Expr, body: impl FnOnce(&mut Self, Expr) -> Expr) -> Expr {
        let temp = self.fresh_temp();
        let body = body(self, Expr::Local(temp.clone()));
        Expr::Case {
            scrutinee: Box::new(subject),
            temp,
            branches: vec![Branch { tests: Vec::new(), bindings: Vec::new(), body }],
        }
    }

    fn binop(
        &mut self,
        op: &Name,
        home: &Name,
        function: &Name,
        left: &can::Expr,
        right: &can::Expr,
    ) -> Expr {
        let prim = match op.as_str() {
            "+" => Some(PrimOp::Add),
            "-" => Some(PrimOp::Sub),
            "*" => Some(PrimOp::Mul),
            "/" => Some(PrimOp::FDiv),
            "//" => Some(PrimOp::IDiv),
            "^" => Some(PrimOp::Pow),
            "==" => Some(PrimOp::Eq),
            "/=" => Some(PrimOp::NotEq),
            "<" => Some(PrimOp::Lt),
            "<=" => Some(PrimOp::Le),
            ">" => Some(PrimOp::Gt),
            ">=" => Some(PrimOp::Ge),
            "&&" => Some(PrimOp::And),
            "||" => Some(PrimOp::Or),
            "++" => Some(PrimOp::Append),
            "::" => Some(PrimOp::Cons),
            _ => None,
        };
        if let Some(op) = prim {
            let float = match op {
                PrimOp::FDiv => true,
                PrimOp::Add
                | PrimOp::Sub
                | PrimOp::Mul
                | PrimOp::Eq
                | PrimOp::NotEq
                | PrimOp::Lt
                | PrimOp::Le
                | PrimOp::Gt
                | PrimOp::Ge => {
                    self.float_nodes.contains(&left.region) && self.float_nodes.contains(&right.region)
                }
                _ => false,
            };
            let int = !float
                && self.int_nodes.contains(&left.region)
                && self.int_nodes.contains(&right.region);
            return Expr::Prim {
                op,
                args: vec![
                    self.expr(left, &TailCtx::No, false),
                    self.expr(right, &TailCtx::No, false),
                ],
                float,
                int,
            };
        }
        match op.as_str() {
            "|>" => self.call(right, std::slice::from_ref(left), &TailCtx::No, false),
            "<|" => self.call(left, std::slice::from_ref(right), &TailCtx::No, false),
            ">>" | "<<" if self.fuse && home.as_str() == "Basics" => self.joined(op, left, right),
            _ => {
                // A named operator function, e.g. `</>` from a package.
                if self
                    .arities
                    .contains_key(&(home.clone(), function.clone()))
                {
                    let home = home.clone();
                    let args = [left.clone(), right.clone()];
                    self.known_call(&home, function, &args)
                } else {
                    Expr::CallClosure {
                        function: Box::new(Expr::Foreign {
                            module: home.clone().into(),
                            name: function.clone().into(),
                        }),
                        args: vec![
                            self.expr(left, &TailCtx::No, false),
                            self.expr(right, &TailCtx::No, false),
                        ],
                    }
                }
            }
        }
    }

    // LET

    fn let_expr(
        &mut self,
        decls: &[can::LetDecl],
        body: &can::Expr,
        tail: &TailCtx,
        is_tail: bool,
    ) -> Expr {
        // Lower declarations first (allocation order), then fold them
        // around the lowered body back to front.
        enum Lowered {
            Single(String, Expr),
            Rec(Vec<(String, Expr)>),
        }

        let mut lowered_decls: Vec<Lowered> = Vec::new();
        for decl in decls {
            match decl {
                can::LetDecl::Def(def) => {
                    let value = self.local_def(def, false);
                    lowered_decls.push(Lowered::Single(def.name.value.to_string(), value));
                }
                can::LetDecl::Recursive(defs) => {
                    let bindings = defs
                        .iter()
                        .map(|def| (def.name.value.to_string(), self.local_def(def, true)))
                        .collect();
                    lowered_decls.push(Lowered::Rec(bindings));
                }
                can::LetDecl::Destruct(pattern, value) => {
                    let temp = self.fresh_temp();
                    let value = self.expr(value, &TailCtx::No, false);
                    lowered_decls.push(Lowered::Single(temp.clone(), value));
                    let mut tests = Vec::new();
                    let mut bindings = Vec::new();
                    self.pattern_tests(
                        pattern,
                        &Expr::Local(temp),
                        &mut tests,
                        &mut bindings,
                    );
                    for (name, path) in bindings {
                        lowered_decls.push(Lowered::Single(name, path));
                    }
                }
            }
        }

        let mut result = self.expr(body, tail, is_tail);
        for decl in lowered_decls.into_iter().rev() {
            result = match decl {
                Lowered::Single(name, value) => Expr::Let {
                    name,
                    value: Box::new(value),
                    body: Box::new(result),
                },
                Lowered::Rec(bindings) => Expr::LetRec {
                    bindings,
                    body: Box::new(result),
                },
            };
        }
        result
    }

    /// The value of a let-bound definition: functions are lifted into
    /// closures over their free variables, plain values lower directly.
    fn local_def(&mut self, def: &can::Def, recursive: bool) -> Expr {
        match def_function(def) {
            None => self.expr(&def.body, &TailCtx::No, false),
            Some((args, body)) => {
                let self_ref = recursive.then(|| (def.name.value.clone(), SelfKind::Local));
                self.lift_named(&def.name.value, args, body, self_ref, def.name.region)
            }
        }
    }

    fn lift_named(
        &mut self,
        def_name: &Name,
        args: &[can::Pattern],
        body: &can::Expr,
        self_ref: Option<(Name, SelfKind)>,
        at: Region,
    ) -> Expr {
        self.counter += 1;
        let name = format!("{}${}{}", self.current_global, def_name, self.counter);
        self.lift_with(name, args, body, self_ref, at)
    }

    /// Closure-convert one function: compute its free variables, emit a
    /// lifted top-level function taking them as leading parameters, and
    /// return the closure allocation.
    fn lift_with(
        &mut self,
        name: String,
        args: &[can::Pattern],
        body: &can::Expr,
        self_ref: Option<(Name, SelfKind)>,
        at: Region,
    ) -> Expr {
        let mut bound: Vec<Name> = Vec::new();
        for arg in args {
            pattern_vars(arg, &mut bound);
        }
        let mut free: BTreeSet<Name> = BTreeSet::new();
        free_vars(body, &mut bound, &mut free);
        let captures: Vec<Name> = free.into_iter().collect();

        self.function(name.clone(), captures.clone(), args, body, self_ref, at);

        Expr::Closure {
            function: name,
            captures: captures
                .into_iter()
                .map(|c| self.local_value(c.as_str()))
                .collect(),
        }
    }

    // CASE

    fn case(
        &mut self,
        scrutinee: &can::Expr,
        branches: &[(can::Pattern, can::Expr)],
        tail: &TailCtx,
        is_tail: bool,
    ) -> Expr {
        if let can::Expr_::VarLocal(name) = &scrutinee.value {
            if crate::generate::list_cursor::takes_a_list_apart(branches) {
                if let Some(cursor) = self.cursors.get(name.as_str()).cloned() {
                    return self.cursor_case(&cursor, branches, tail, is_tail);
                }
            }
        }
        let temp = self.fresh_temp();
        // `case ( a, b ) of ( p, q ) -> …`: a pair made to be taken apart
        // again by the patterns. Each part is matched where it is, and no
        // pair is made. (Not when a branch wants the pair itself: a name for
        // the whole of it.)
        let mut parts: Vec<(String, Expr)> = Vec::new();
        if let can::Expr_::Tuple(a, b, rest) = &scrutinee.value {
            let apart = branches.iter().all(|(pattern, _)| {
                matches!(pattern.value, can::Pattern_::Tuple(..) | can::Pattern_::Anything)
            });
            if apart {
                for item in [&**a, &**b].into_iter().chain(rest.iter()) {
                    let part = self.fresh_temp();
                    let value = self.expr(item, &TailCtx::No, false);
                    parts.push((part, value));
                }
            }
        }
        let scrutinee = if parts.is_empty() {
            self.expr(scrutinee, &TailCtx::No, false)
        } else {
            Expr::Unit
        };
        let subject = Expr::Local(temp.clone());

        let mut lowered: Vec<Branch> = Vec::new();
        let mut exhaustive = false;
        for (pattern, body) in branches {
            let mut tests = Vec::new();
            let mut bindings = Vec::new();
            match &pattern.value {
                can::Pattern_::Tuple(pa, pb, prest) if !parts.is_empty() => {
                    let patterns = [&**pa, &**pb].into_iter().chain(prest.iter());
                    for (pattern, (part, _)) in patterns.zip(&parts) {
                        self.pattern_tests(pattern, &Expr::Local(part.clone()), &mut tests, &mut bindings);
                    }
                }
                _ => self.pattern_tests(pattern, &subject, &mut tests, &mut bindings),
            }
            let body = self.expr(body, tail, is_tail);
            let catch_all = tests.is_empty();
            lowered.push(Branch {
                tests,
                bindings,
                body,
            });
            if catch_all {
                // Later branches are unreachable.
                exhaustive = true;
                break;
            }
        }
        if !exhaustive {
            lowered.push(Branch {
                tests: Vec::new(),
                bindings: Vec::new(),
                body: Expr::Crash(
                    "missing case branch (exhaustiveness checking should have caught this)"
                        .to_string(),
                ),
            });
        }

        let_all(
            parts,
            Expr::Case {
                scrutinee: Box::new(scrutinee),
                temp,
                branches: lowered,
            },
        )
    }

    /// The tests and bindings for matching `pattern` against `subject` —
    /// the IR twin of the JS backend's `pattern_tests`.
    fn pattern_tests(
        &mut self,
        pattern: &can::Pattern,
        subject: &Expr,
        tests: &mut Vec<(Expr, Test)>,
        bindings: &mut Vec<(String, Expr)>,
    ) {
        use can::Pattern_::*;
        let get = |of: &Expr, step: Step| Expr::GetField {
            of: Box::new(of.clone()),
            step,
        };
        match &pattern.value {
            Anything | Unit => {}
            Var(name) => bindings.push((name.to_string(), subject.clone())),
            Alias(inner, name) => {
                bindings.push((name.value.to_string(), subject.clone()));
                self.pattern_tests(inner, subject, tests, bindings);
            }
            Chr(c) => tests.push((subject.clone(), Test::IsChr(*c))),
            Str(s) => tests.push((subject.clone(), Test::IsStr(s.clone()))),
            Int(n) => tests.push((subject.clone(), Test::IsInt(*n))),
            Record(fields) => {
                for field in fields {
                    bindings.push((
                        field.value.to_string(),
                        Expr::Access {
                            record: Box::new(subject.clone()),
                            field: field.value.clone().into(),
                            at: None,
                            shape: None,
                        },
                    ));
                }
            }
            Tuple(a, b, rest) => {
                self.pattern_tests(a, &get(subject, Step::TupleField(0)), tests, bindings);
                self.pattern_tests(b, &get(subject, Step::TupleField(1)), tests, bindings);
                if let Some(c) = rest.first() {
                    self.pattern_tests(c, &get(subject, Step::TupleField(2)), tests, bindings);
                }
            }
            Ctor(home, _union, ctor, args) => {
                match (home.as_str(), ctor.name.as_str()) {
                    ("Basics", "True") => tests.push((subject.clone(), Test::IsBool(true))),
                    ("Basics", "False") => tests.push((subject.clone(), Test::IsBool(false))),
                    _ => {
                        if ctor.num_ctors > 1 {
                            tests.push((
                                subject.clone(),
                                Test::IsCtor {
                                    name: ctor.name.clone().into(),
                                    index: ctor.index,
                                },
                            ));
                        }
                    }
                }
                for (i, arg) in args.iter().enumerate() {
                    self.pattern_tests(
                        arg,
                        &get(subject, Step::CtorArg(i as u32)),
                        tests,
                        bindings,
                    );
                }
            }
            List(items) => {
                let mut current = subject.clone();
                for item in items {
                    tests.push((current.clone(), Test::IsCons));
                    self.pattern_tests(item, &get(&current, Step::ListHead), tests, bindings);
                    current = get(&current, Step::ListTail);
                }
                tests.push((current, Test::IsNil));
            }
            Cons(head, tail) => {
                tests.push((subject.clone(), Test::IsCons));
                self.pattern_tests(head, &get(subject, Step::ListHead), tests, bindings);
                self.pattern_tests(tail, &get(subject, Step::ListTail), tests, bindings);
            }
        }
    }
}

// FREE VARIABLES — which locals a lambda body references from its
// enclosing scope; they become the lifted function's captures.

fn pattern_vars(pattern: &can::Pattern, out: &mut Vec<Name>) {
    use can::Pattern_::*;
    match &pattern.value {
        Anything | Unit | Chr(_) | Str(_) | Int(_) => {}
        Var(name) => out.push(name.clone()),
        Record(fields) => out.extend(fields.iter().map(|f| f.value.clone())),
        Alias(inner, name) => {
            out.push(name.value.clone());
            pattern_vars(inner, out);
        }
        Tuple(a, b, rest) => {
            pattern_vars(a, out);
            pattern_vars(b, out);
            for c in rest {
                pattern_vars(c, out);
            }
        }
        Ctor(_, _, _, args) => {
            for arg in args {
                pattern_vars(arg, out);
            }
        }
        List(items) => {
            for item in items {
                pattern_vars(item, out);
            }
        }
        Cons(head, tail) => {
            pattern_vars(head, out);
            pattern_vars(tail, out);
        }
    }
}

fn free_vars(expr: &can::Expr, bound: &mut Vec<Name>, out: &mut BTreeSet<Name>) {
    use can::Expr_::*;
    match &expr.value {
        VarLocal(name) => {
            if !bound.contains(name) {
                out.insert(name.clone());
            }
        }
        VarTopLevel(_) | VarForeign(..) | VarCtor(..) | Chr(_) | Str(_) | Int(_) | Float(_)
        | Accessor(_) | Unit | Shader(_) => {}
        List(items) => {
            for item in items {
                free_vars(item, bound, out);
            }
        }
        Negate(inner) => free_vars(inner, bound, out),
        Binop(_, _, _, left, right) => {
            free_vars(left, bound, out);
            free_vars(right, bound, out);
        }
        Lambda(args, body) => {
            let depth = bound.len();
            for arg in args {
                pattern_vars(arg, bound);
            }
            free_vars(body, bound, out);
            bound.truncate(depth);
        }
        Call(func, args) => {
            free_vars(func, bound, out);
            for arg in args {
                free_vars(arg, bound, out);
            }
        }
        If(branches, otherwise) => {
            for (condition, branch) in branches {
                free_vars(condition, bound, out);
                free_vars(branch, bound, out);
            }
            free_vars(otherwise, bound, out);
        }
        Let(decls, body) => {
            let depth = bound.len();
            // All let names are in scope everywhere in the let (they are
            // already dependency-sorted, so this cannot hide a real
            // reference to an outer binding — shadowing is illegal).
            for decl in decls {
                match decl {
                    can::LetDecl::Def(def) => bound.push(def.name.value.clone()),
                    can::LetDecl::Recursive(defs) => {
                        bound.extend(defs.iter().map(|d| d.name.value.clone()))
                    }
                    can::LetDecl::Destruct(pattern, _) => pattern_vars(pattern, bound),
                }
            }
            for decl in decls {
                match decl {
                    can::LetDecl::Def(def) => {
                        let inner_depth = bound.len();
                        for arg in &def.args {
                            pattern_vars(arg, bound);
                        }
                        free_vars(&def.body, bound, out);
                        bound.truncate(inner_depth);
                    }
                    can::LetDecl::Recursive(defs) => {
                        for def in defs {
                            let inner_depth = bound.len();
                            for arg in &def.args {
                                pattern_vars(arg, bound);
                            }
                            free_vars(&def.body, bound, out);
                            bound.truncate(inner_depth);
                        }
                    }
                    can::LetDecl::Destruct(_, value) => free_vars(value, bound, out),
                }
            }
            free_vars(body, bound, out);
            bound.truncate(depth);
        }
        Case(scrutinee, branches) => {
            free_vars(scrutinee, bound, out);
            for (pattern, branch) in branches {
                let depth = bound.len();
                pattern_vars(pattern, bound);
                free_vars(branch, bound, out);
                bound.truncate(depth);
            }
        }
        Access(record, _) => free_vars(record, bound, out),
        Update(record, fields) => {
            free_vars(record, bound, out);
            for (_, value) in fields {
                free_vars(value, bound, out);
            }
        }
        Record(fields) => {
            for (_, value) in fields {
                free_vars(value, bound, out);
            }
        }
        Tuple(a, b, rest) => {
            free_vars(a, bound, out);
            free_vars(b, bound, out);
            for c in rest {
                free_vars(c, bound, out);
            }
        }
    }
}

// TAIL CALLS — the IR twin of the JS backend's detection.

fn is_self_ref(expr: &can::Expr, name: &Name, kind: SelfKind) -> bool {
    match (&expr.value, kind) {
        (can::Expr_::VarTopLevel(n), SelfKind::TopLevel) => n == name,
        (can::Expr_::VarLocal(n), SelfKind::Local) => n == name,
        _ => false,
    }
}

fn has_self_tail_call(name: &Name, kind: SelfKind, arity: usize, body: &can::Expr) -> bool {
    use can::Expr_::*;
    match &body.value {
        Call(func, args) => is_self_ref(func, name, kind) && args.len() == arity,
        If(branches, otherwise) => {
            branches
                .iter()
                .any(|(_, b)| has_self_tail_call(name, kind, arity, b))
                || has_self_tail_call(name, kind, arity, otherwise)
        }
        Let(decls, inner) => {
            // A let definition of the same name would capture the name
            // (cannot happen — shadowing is illegal — but stay safe).
            let shadowed = decls.iter().any(|decl| match decl {
                can::LetDecl::Def(def) => def.name.value == *name,
                can::LetDecl::Recursive(defs) => defs.iter().any(|d| d.name.value == *name),
                can::LetDecl::Destruct(..) => false,
            });
            !shadowed && has_self_tail_call(name, kind, arity, inner)
        }
        Case(_, branches) => branches
            .iter()
            .any(|(_, b)| has_self_tail_call(name, kind, arity, b)),
        Binop(op, _, _, _, right) if matches!(op.as_str(), "||" | "&&") => {
            has_self_tail_call(name, kind, arity, right)
        }
        _ => false,
    }
}

/// Does the body contain, in tail position, a cons onto a call to itself?
fn has_cons_tail_call(name: &Name, kind: SelfKind, arity: usize, body: &can::Expr) -> bool {
    use can::Expr_::*;
    match &body.value {
        Binop(..) => {
            crate::generate::list_cursor::cons_onto_self(body, name, kind.as_ref(), arity).is_some()
        }
        If(branches, otherwise) => {
            branches
                .iter()
                .any(|(_, b)| has_cons_tail_call(name, kind, arity, b))
                || has_cons_tail_call(name, kind, arity, otherwise)
        }
        Let(_, inner) => has_cons_tail_call(name, kind, arity, inner),
        Case(_, branches) => branches
            .iter()
            .any(|(_, b)| has_cons_tail_call(name, kind, arity, b)),
        _ => false,
    }
}

/// Built-in kernel functions that have an exported `rtb$Module$name` symbol
/// (defined in `native_runtime.rs`) and can therefore be called directly,
/// bypassing the closure/apply machinery. Returns the arity; a call is only
/// lowered to `CallBuiltin` when it is saturated to exactly this arity.
///
/// This list must stay in sync with the `#[export_name = "rtb$…"]`
/// attributes in the native runtime, and `builtin_arities_match_the_runtime`
/// below holds it to that. An arity that is too small is not a slow path, it
/// is a call with an argument missing: `List.filterMap` was listed as taking
/// one, so `List.filterMap f` on its own — a partial application — called the
/// runtime with whatever the second argument register held.
include!(concat!(env!("OUT_DIR"), "/kernel_arities.rs"));

/// The symbol of the global that holds a kernel function as a value.
fn foreign_symbol(module: &Name, name: &Name) -> String {
    format!("${}${}", module.as_str().replace('.', "$"), name)
}

/// How many arguments the kernel function `module.name` takes, if the
/// runtime has a way in for a call that gives it all of them (`rtk$…`, see
/// `kernel_direct!` there: it makes one for a function of up to five).
fn kernel_arity(module: &Name, name: &Name) -> Option<usize> {
    let symbol = foreign_symbol(module, name);
    let at = KERNEL_ARITIES.binary_search_by(|(known, _)| (*known).cmp(symbol.as_str())).ok()?;
    let arity = KERNEL_ARITIES[at].1;
    (1..=5).contains(&arity).then_some(arity)
}

/// How a function handed to a combinator is called where the combinator
/// calls it: with every argument it takes.
enum Callee<'a> {
    /// A lambda, written where it is used: its parameters, and its body.
    Lambda(&'a [can::Pattern], &'a can::Expr),
    /// A function of the program's, and the arguments it has been given
    /// already.
    Direct(String, Vec<Expr>),
    /// One of the runtime's, likewise.
    Builtin(String, Vec<Expr>),
    /// An operator the backends write out.
    Prim(PrimOp),
    PrimOf(PrimOp, Vec<Expr>),
    Ctor(super::Name, u32),
    /// Any other function: a value, called as one.
    Value(Expr),
}

const JUST: (&str, u32) = ("Just", 0);
const NOTHING: (&str, u32) = ("Nothing", 1);
const OK: (&str, u32) = ("Ok", 0);
const ERR: (&str, u32) = ("Err", 1);

fn ctor((name, index): (&str, u32), args: Vec<Expr>) -> Expr {
    Expr::Ctor { name: name.into(), index, args }
}

/// An item of the pair `pair`.
fn item(pair: &Expr, at: u32) -> Expr {
    Expr::GetField { of: Box::new(pair.clone()), step: Step::TupleField(at) }
}

/// The functions of elm/core that `Lowerer::combinator` writes as the
/// `case` each is, and how many arguments each takes.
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

fn direct_builtin(module: &Name, name: &Name) -> Option<usize> {
    Some(match (module.as_str(), name.as_str()) {
        ("Basics", "modBy") | ("Basics", "remainderBy") => 2,
        ("Basics", "clamp") => 3,
        ("List", "map") | ("List", "filter") | ("List", "member") | ("List", "range")
        | ("List", "repeat") | ("List", "indexedMap") => 2,
        ("List", "foldl") | ("List", "foldr") | ("List", "map2") => 3,
        ("List", "length") | ("List", "reverse") | ("List", "sum") | ("List", "product")
        | ("List", "head") | ("List", "tail") | ("List", "concat") | ("List", "isEmpty") => 1,
        ("List", "take") | ("List", "drop") | ("List", "filterMap") => 2,
        ("String", "fromInt") | ("String", "fromFloat") | ("String", "length") => 1,
        ("String", "join") => 2,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every `rtb$Module$name` the runtime exports takes as many arguments as
    /// `direct_builtin` says a saturated call has.
    #[test]
    fn builtin_arities_match_the_runtime() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/src/generate/native_runtime.rs");
        let bytes = std::fs::read(path).expect("read the native runtime");
        let source = String::from_utf8_lossy(&bytes);
        let marker = "export_name = \"rtb$";
        let mut seen = 0;
        for (at, _) in source.match_indices(marker) {
            let rest = &source[at + marker.len()..];
            let symbol = &rest[..rest.find('"').expect("closing quote")];
            let (module, name) = symbol.split_once('$').expect("rtb$Module$name");
            let after = rest[rest.find(']').expect("closing bracket") + 1..].trim_start();
            let arity = if after.starts_with("unsafe extern") || after.starts_with("pub unsafe extern") {
                // `fn name(a: u64, b: u64) -> u64`
                let params = &after[after.find('(').unwrap() + 1..after.find(')').unwrap()];
                params.split(',').filter(|param| !param.trim().is_empty()).count()
            } else {
                // `list_mapn!(#[export_name = …] name, apN, a, b);` — the
                // function, and one list for each name after `apN`.
                let lists = &after[..after.find(')').expect("end of the macro call")];
                lists.split(',').count() - 2 + 1
            };
            assert_eq!(
                direct_builtin(&Name::from(module), &Name::from(name)),
                Some(arity),
                "rtb${module}${name} takes {arity} arguments in the runtime"
            );
            seen += 1;
        }
        assert!(seen >= 27, "found only {seen} exported builtins: has the runtime's spelling changed?");
    }
}
