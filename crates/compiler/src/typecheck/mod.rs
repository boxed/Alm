//! Port of `Type.Constrain.*` and `Type.Solve` — Hindley-Milner inference.
//!
//! The Haskell compiler builds a constraint tree and solves it with
//! rank-based generalization. alm infers directly (Algorithm W style),
//! generalizing at each dependency-sorted definition group, which produces
//! the same types for the same programs.

pub mod types;

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use crate::ast::canonical as can;
use crate::builtins;
use crate::data::fxhash::{FxHashMap, FxHashSet};
use crate::data::Name;
use crate::interface::Interfaces;
use crate::reporting::Region;
pub use types::ClosedTypes;
use types::{Content, FlatType, Pool, Super, Variable};

#[derive(Debug, Clone)]
pub struct Error {
    pub message: String,
    pub region: Region,
    /// A report rendered the way `Reporting.Error.Type` does. Sites that have
    /// been given elm's category and expectation build one; the rest still fall
    /// back to `message`.
    pub report: Option<crate::reporting::Report>,
}

impl Error {
    fn plain(message: String, region: Region) -> Error {
        Error { message, region, report: None }
    }
}

/// Where an expectation came from, in elm's terms — enough to build the
/// `Expected` that decides a report's wording. The expected *type* is filled in
/// from the pool when a unification actually fails.
#[derive(Debug, Clone)]
pub enum Expect {
    /// The definition's type annotation: name, arity, sub-context.
    Annotation(Name, usize, TSubContext),
    /// A surrounding expression: the region to show, and what it is.
    Context(Region, TContext),
}

use crate::reporting::type_error::{
    Category as TCategory, Context as TContext, ErrorType, Expected as TExpected,
    MaybeName as TMaybeName, PCategory as TPCategory, PContext as TPContext,
    PExpected as TPExpected, SubContext as TSubContext,
};

/// A polymorphic type. `free` maps type variable names that must NOT be
/// re-instantiated (because they are shared with the enclosing scope) to
/// their live pool variables; every other variable in `tipe` is quantified.
#[derive(Clone)]
struct Scheme {
    tipe: can::Type,
    free: HashMap<Name, Variable>,
}

impl Scheme {
    fn closed(tipe: can::Type) -> Scheme {
        Scheme {
            tipe,
            free: HashMap::new(),
        }
    }
}

#[derive(Clone)]
enum Binding {
    Scheme(Scheme),
    Mono(Variable),
}

struct UnionInfo {
    vars: Vec<Name>,
    ctor_args: HashMap<Name, Vec<can::Type>>,
}

pub struct Checker<'a> {
    pool: Pool,
    globals: HashMap<Name, Binding>,
    scopes: Vec<HashMap<Name, Binding>>,
    /// The unions a constructor has been looked up in so far, by home and
    /// name: see `union_info`.
    unions: HashMap<(Name, Name), UnionInfo>,
    /// The unions this module declares.
    own_unions: &'a [can::Union],
    interfaces: &'a Interfaces,
    module_name: Name,
    /// Which variable references were written as `(op)`, by region.
    operator_refs: &'a HashMap<Region, Name>,
    /// Rigid type variables introduced by enclosing annotations; inner
    /// annotations reuse them so `a` means the same thing throughout.
    rigid_scope: Vec<HashMap<Name, Variable>>,
    errors: Vec<Error>,
    /// Every inferred expression's `(region, result variable)`, in source
    /// order. After each definition is generalized, the slice belonging to
    /// its body is zonked into `node_types` using that definition's naming
    /// state, so a subexpression's captured type shares variable names with
    /// the enclosing function's scheme. Monomorphization relies on that
    /// alignment to substitute structurally.
    node_vars: Vec<(Region, Variable)>,
    /// Each `<`/`>`/`<=`/`>=`/`==`/`/=` application: its region, its left
    /// operand's type, and whether it asks for equality rather than order.
    /// Resolved into `Checked::scalar_comparisons` at the end.
    comparisons: Vec<(Region, Variable, bool)>,
    /// Whether to build `node_types` at all — only the monomorphizing
    /// backends read it, and materializing a type per expression is the
    /// single most expensive thing the checker does.
    want_node_types: bool,
    node_types: FxHashMap<Region, can::Type>,
    /// Depth of `let` nesting during inference. Inner (local) definitions
    /// compute their schemes but must NOT freeze node types: at that moment
    /// the enclosing body's later unifications have not happened yet, so an
    /// eager zonk captures variables under names that no longer correspond to
    /// anything once those variables merge with the enclosing definition's
    /// (which the enclosing sweep names differently). Locals' nodes stay in
    /// `node_vars` and are zonked by the enclosing top-level definition's
    /// sweep, in one consistent naming state.
    let_depth: usize,
    /// Module-wide counter for anonymously-named zonk variables. Each
    /// definition's `GeneralizeState` starts here and writes back, so no two
    /// naming states can hand out the same anonymous name. Names are pinned on
    /// the pool variables (`variable_to_type`) and node types survive across
    /// states; monomorphization then substitutes BY NAME — two distinct
    /// variables sharing a name (an inner `let acc = identity` pinned "a" by
    /// its own state, and the enclosing unannotated def's scheme also naming
    /// its first variable "a") would make the outer substitution capture the
    /// inner node's variable and specialize it at the wrong type.
    zonk_name_counter: usize,
}

/// The result of checking a module: the type of every top-level definition
/// plus the concrete (zonked) type of every expression, keyed by source
/// region. `node_types` is what monomorphization consumes.
pub struct Checked {
    pub types: HashMap<Name, can::Type>,
    pub node_types: FxHashMap<Region, can::Type>,
    /// See `can::Module::scalar_comparisons`, which this is for.
    pub scalar_comparisons: HashSet<Region>,
}

/// Check a single module with no user imports (single-file mode).
pub fn check(module: &can::Module) -> Result<(), Vec<Error>> {
    let interfaces = Interfaces::new();
    check_module(module, &interfaces).map(|_| ())
}

/// Check a module against the interfaces of its dependencies. Returns the
/// inferred type of every top-level definition plus the per-expression
/// types monomorphization consumes.
pub fn check_module(
    module: &can::Module,
    interfaces: &Interfaces,
) -> Result<Checked, Vec<Error>> {
    check_module_with(module, interfaces, true)
}

/// `want_node_types` builds the per-expression type table that
/// monomorphization consumes. The JS backend never looks at it — the one thing
/// it wants to know about expression types is `Checked::scalar_comparisons`,
/// which is always computed — and filling it in is a quarter of type checking,
/// so a JS build asks for it to be skipped.
pub fn check_module_with(
    module: &can::Module,
    interfaces: &Interfaces,
    want_node_types: bool,
) -> Result<Checked, Vec<Error>> {
    check_module_in(module, interfaces, want_node_types, &mut ClosedTypes::default())
}

/// As `check_module_with`, keeping what it learns about variable-free types
/// in `closed` for the next module.
///
/// A project's modules are checked against the same interfaces, and mostly
/// mention the same types: the application's model, its messages. Whoever
/// checks many modules in a row hands each the same table, so the model is
/// taken in once rather than once per module that mentions it. Nothing about
/// a module's result depends on what the table already held.
pub fn check_module_in(
    module: &can::Module,
    interfaces: &Interfaces,
    want_node_types: bool,
    closed: &mut ClosedTypes,
) -> Result<Checked, Vec<Error>> {
    let mut checker = Checker {
        pool: Pool::new(std::mem::take(closed)),
        globals: HashMap::new(),
        scopes: Vec::new(),
        unions: HashMap::new(),
        own_unions: &module.unions,
        interfaces,
        module_name: module.name.clone(),
        operator_refs: &module.operator_refs,
        rigid_scope: Vec::new(),
        zonk_name_counter: 0,
        let_depth: 0,
        errors: Vec::new(),
        node_vars: Vec::new(),
        comparisons: Vec::new(),
        want_node_types,
        node_types: FxHashMap::default(),
    };

    for port in &module.ports {
        checker.globals.insert(
            port.name.clone(),
            Binding::Scheme(Scheme::closed(port.tipe.clone())),
        );
    }

    // Effect module: `command`/`subscription` are compiler-provided helpers.
    //   command      : home.CmdType a -> Platform.Cmd a
    //   subscription : home.SubType a -> Platform.Sub a
    // `a` is quantified (empty `free`), so each use instantiates a fresh msg.
    if let Some(manager) = &module.manager {
        use can::Type;
        let var = || Type::Var(Name::from("a"));
        let leaf = |type_name: &Name| {
            Type::Type(module.name.clone(), type_name.clone(), Rc::new(vec![var()]))
        };
        let wrap = |home: &str, ctor: &str| {
            Type::Type(Name::from(home), Name::from(ctor), Rc::new(vec![var()]))
        };
        let mut inject = |name: &str, arg: Type, result: Type| {
            checker.globals.insert(
                Name::from(name),
                Binding::Scheme(Scheme::closed(Type::Lambda(Rc::new(arg), Rc::new(result)))),
            );
        };
        match manager {
            can::Manager::Cmd(c) => inject("command", leaf(c), wrap("Platform.Cmd", "Cmd")),
            can::Manager::Sub(s) => {
                inject("subscription", leaf(s), wrap("Platform.Sub", "Sub"))
            }
            can::Manager::Fx(c, s) => {
                inject("command", leaf(c), wrap("Platform.Cmd", "Cmd"));
                inject("subscription", leaf(s), wrap("Platform.Sub", "Sub"));
            }
        }
    }

    for group in &module.decls {
        checker.check_decl_group(group);
    }

    // Effect module: unify the manager entry points so their `state`/`selfMsg`/
    // `msg` are consistent, and pin their stored types (see
    // `constrain_effect_manager`). A no-op for ordinary modules.
    let manager_types = match &module.manager {
        Some(manager) => checker.constrain_effect_manager(&module.name, manager),
        None => Vec::new(),
    };

    if checker.errors.is_empty() {
        let mut types = HashMap::new();
        for (name, binding) in &checker.globals {
            if let Binding::Scheme(scheme) = binding {
                types.insert(name.clone(), scheme.tipe.clone());
            }
        }
        // Overwrite the entry points with their pinned (mutually-unified) types.
        for (name, tipe) in manager_types {
            types.insert(name, tipe);
        }
        // Asked only now, with every definition checked: a comparison's
        // operand is a scalar if that is what its variable finally resolved
        // to, and one left polymorphic (`comparable`) is still a variable.
        let comparisons = std::mem::take(&mut checker.comparisons);
        let scalar_comparisons = comparisons
            .into_iter()
            .filter(|&(_, operand, equality)| checker.is_scalar(operand, equality))
            .map(|(region, _, _)| region)
            .collect();
        *closed = std::mem::take(&mut checker.pool.closed);
        Ok(Checked {
            types,
            node_types: checker.node_types,
            scalar_comparisons,
        })
    } else {
        *closed = std::mem::take(&mut checker.pool.closed);
        Err(sorted(checker.errors))
    }
}

/// Report errors in source order. elm's solver discovers them in constraint
/// order — an enclosing expression's expectation after the sub-expressions it
/// contains — but prints the enclosing one first, so ordering by where each
/// error starts is what reproduces its output.
fn sorted(mut errors: Vec<Error>) -> Vec<Error> {
    errors.sort_by_key(|e| (e.region.start.row, e.region.start.col));
    errors
}

type Infer<T> = Result<T, Error>;

impl Checker<'_> {
    // ENVIRONMENT

    fn lookup(&self, name: &Name) -> Option<&Binding> {
        for scope in self.scopes.iter().rev() {
            if let Some(binding) = scope.get(name) {
                return Some(binding);
            }
        }
        self.globals.get(name)
    }

    fn bind_local(&mut self, name: Name, binding: Binding) {
        self.scopes
            .last_mut()
            .expect("bind_local requires an open scope")
            .insert(name, binding);
    }

    /// Pool variables that appear in monomorphic bindings currently in
    /// scope; generalization must not quantify them.
    fn env_free_vars(&mut self) -> FxHashSet<Variable> {
        let mut mono_vars = Vec::new();
        for scope in &self.scopes {
            for binding in scope.values() {
                match binding {
                    Binding::Mono(var) => mono_vars.push(*var),
                    Binding::Scheme(scheme) => {
                        mono_vars.extend(scheme.free.values().copied())
                    }
                }
            }
        }
        for binding in self.globals.values() {
            if let Binding::Mono(var) = binding {
                mono_vars.push(*var);
            }
        }
        for scope in &self.rigid_scope {
            mono_vars.extend(scope.values().copied());
        }
        let mut free = FxHashSet::default();
        for var in mono_vars {
            self.collect_free(var, &mut free);
        }
        free
    }

    /// Add every variable reachable from `var` to `free`.
    ///
    /// Iterative and borrowing, for the same reason `Pool::occurs` is: this
    /// runs over the whole environment on every generalization, and going
    /// through `content()` would clone each structure — a record's field map
    /// included — just to look at its children.
    fn collect_free(&mut self, var: Variable, free: &mut FxHashSet<Variable>) {
        let mut stack = vec![var];
        while let Some(next) = stack.pop() {
            let root = self.pool.find(next);
            // A closed type has no variable in it to keep from being
            // quantified, and nothing about it is still to be decided.
            if self.pool.closed_id(root).is_some() {
                continue;
            }
            if !free.insert(root) {
                continue;
            }
            self.pool.push_children_of(root, &mut stack);
        }
    }

    // DECLARATION GROUPS

    fn check_decl_group(&mut self, group: &can::DeclGroup) {
        match group {
            can::DeclGroup::Value(def) => {
                let name = def.name.value.clone();
                match self.check_def(def) {
                    Ok(scheme) => {
                        self.globals.insert(name, Binding::Scheme(scheme));
                    }
                    Err(error) => {
                        self.errors.push(error);
                        self.globals.insert(
                            name,
                            Binding::Scheme(Scheme::closed(can::Type::Var(Name::from("a")))),
                        );
                    }
                }
            }
            can::DeclGroup::Recursive(defs) => {
                let result = self.check_recursive_defs(defs, |checker, name, binding| {
                    checker.globals.insert(name, binding);
                });
                if let Err(error) = result {
                    self.errors.push(error);
                    for def in defs {
                        self.globals.insert(
                            def.name.value.clone(),
                            Binding::Scheme(Scheme::closed(can::Type::Var(Name::from("a")))),
                        );
                    }
                }
            }
        }
    }

    /// Check a group of mutually recursive function definitions:
    /// pre-bind every name, infer every body, then generalize together.
    fn check_recursive_defs(
        &mut self,
        defs: &[can::Def],
        mut bind: impl FnMut(&mut Checker, Name, Binding),
    ) -> Infer<()> {
        // Pre-bind: annotated defs get their annotation as a scheme
        // (recursion may use them polymorphically); unannotated defs get a
        // monomorphic variable.
        let mut mono_vars = Vec::new();
        self.scopes.push(HashMap::new());
        for def in defs {
            let binding = match &def.annotation {
                Some(annotation) => {
                    Binding::Scheme(Scheme::closed(annotation.clone()))
                }
                None => {
                    let var = self.pool.fresh_var();
                    mono_vars.push(Some(var));
                    Binding::Mono(var)
                }
            };
            if def.annotation.is_some() {
                mono_vars.push(None);
            }
            self.bind_local(def.name.value.clone(), binding);
        }

        // Body node ranges, one per def, so each can be zonked under its
        // own scheme's naming during the generalization pass below.
        let mut bounds: Vec<(usize, usize)> = Vec::with_capacity(defs.len());
        let result = (|| {
            for (def, mono) in defs.iter().zip(&mono_vars) {
                let start = self.node_vars.len();
                let def_type = self.infer_def_type(def)?;
                bounds.push((start, self.node_vars.len()));
                if let Some(var) = mono {
                    self.unify(*var, def_type, def.name.region, || {
                        format!("The definition of `{}`", def.name.value)
                    })?;
                }
            }
            Ok(())
        })();

        self.scopes.pop();
        result?;

        // Generalize after the whole group.
        for ((def, mono), (start, end)) in defs.iter().zip(&mono_vars).zip(&bounds) {
            let scheme = match (&def.annotation, mono) {
                (Some(annotation), _) => {
                    let mut reserved = HashSet::new();
                    Self::collect_tyvar_names(annotation, &mut reserved);
                    let mut state = Self::fresh_generalize_state(reserved);
                    state.counter = self.zonk_name_counter;
                    // Defer nodes that still mention unresolved enclosing
                    // variables (see `check_def`'s annotated arm).
                    let env_free = self.env_free_vars();
                    self.zonk_nodes(*start, *end, &mut state, &env_free);
                    self.zonk_name_counter = state.counter;
                    Scheme::closed(annotation.clone())
                }
                // Local recursive groups (let_depth > 0) must not freeze
                // node types eagerly — the enclosing top-level sweep zonks
                // them once all unifications land, exactly like `check_def`'s
                // unannotated arm.
                (None, Some(var)) if self.let_depth > 0 => self.generalize_scheme(*var),
                (None, Some(var)) => self.generalize_and_zonk(*var, *start, *end, def.name.region),
                (None, None) => unreachable!(),
            };
            bind(self, def.name.value.clone(), Binding::Scheme(scheme));
        }
        Ok(())
    }

    /// Infer (and, when annotated, check) the type of one definition.
    /// Returns the generalizable scheme for non-recursive bindings.
    fn check_def(&mut self, def: &can::Def) -> Infer<Scheme> {
        let body_start = self.node_vars.len();
        let def_type = self.infer_def_type(def)?;
        let body_end = self.node_vars.len();
        match &def.annotation {
            Some(annotation) => {
                // Body nodes already resolve to the annotation's rigid
                // variables, so a fresh naming state reproduces those names.
                // Reserve those names so an inner `let`-helper's fresh names
                // cannot collide with them (see `GeneralizeState::reserved`).
                //
                // The annotation fixes THIS definition's type, but its body can
                // still reference enclosing variables that are not yet resolved
                // (an inner annotated `let` inside a lambda whose parameter is
                // only pinned by the enclosing application). Freezing such a
                // node now would capture a bare type/row variable and drive the
                // wrong specialization — defer it to an enclosing scope's zonk,
                // exactly as the unannotated path does.
                let mut reserved = HashSet::new();
                Self::collect_tyvar_names(annotation, &mut reserved);
                let mut state = Self::fresh_generalize_state(reserved);
                state.counter = self.zonk_name_counter;
                let env_free = self.env_free_vars();
                self.zonk_nodes(body_start, body_end, &mut state, &env_free);
                self.zonk_name_counter = state.counter;
                Ok(Scheme::closed(annotation.clone()))
            }
            None => {
                if self.let_depth > 0 {
                    // A local definition: compute the scheme (with pinned
                    // names, so the enclosing sweep reuses them for the same
                    // variables) but freeze NO node types — see `let_depth`.
                    Ok(self.generalize_scheme(def_type))
                } else {
                    Ok(self.generalize_and_zonk(def_type, body_start, body_end, def.name.region))
                }
            }
        }
    }

    /// Infer the full type of a definition (args -> body), checking it
    /// against the annotation when there is one.
    fn infer_def_type(&mut self, def: &can::Def) -> Infer<Variable> {
        self.scopes.push(HashMap::new());

        // Instantiate the annotation first so its rigid variables are in
        // scope for annotations on inner `let` definitions.
        let expected = def.annotation.as_ref().map(|annotation| {
            let mut substitutions = self.flatten_rigid_scope();
            let expected = self.type_to_variable(annotation, &mut substitutions, true);
            self.rigid_scope.push(substitutions);
            expected
        });

        let result = (|| {
            let mut arg_vars = Vec::new();
            for arg in &def.args {
                arg_vars.push(self.infer_pattern(arg)?);
            }
            // When there is an annotation, constrain each parameter to its
            // annotated type *before* inferring the body. Elm checks
            // arguments against the annotation up front; without this, a
            // `let` binding that generalizes mid-body (e.g. `x = config.add`)
            // would capture an under-constrained parameter type and be
            // generalized too eagerly, producing spurious mismatches later.
            // Peel one arrow per parameter; what is left is the type the body
            // must have, which is what elm checks the body against (and what it
            // names in "the type annotation on `f` says it should be").
            let mut annotated_result = None;
            if let Some(expected) = expected {
                let mut remaining = expected;
                let mut peeled = 0;
                for &arg_var in &arg_vars {
                    let root = self.pool.find(remaining);
                    match self.pool.content(root) {
                        Content::Structure(FlatType::Fun(arg_type, result_type)) => {
                            self.unify(arg_type, arg_var, def.name.region, || {
                                format!(
                                    "An argument to `{}` does not match its annotation",
                                    def.name.value
                                )
                            })?;
                            remaining = result_type;
                            peeled += 1;
                        }
                        _ => break,
                    }
                }
                if peeled == arg_vars.len() {
                    annotated_result = Some(remaining);
                }
            }
            let body_var = match annotated_result {
                Some(result_var) => {
                    self.check_annotated_body(&def.body, result_var, &def.name.value, arg_vars.len())?
                }
                None => self.infer_expr(&def.body)?,
            };
            let mut def_type = body_var;
            for arg in arg_vars.into_iter().rev() {
                def_type = self.pool.fresh(Content::Structure(FlatType::Fun(arg, def_type)));
            }
            if let Some(expected) = expected {
                if annotated_result.is_none() {
                    self.unify(expected, def_type, def.name.region, || {
                        format!(
                            "Something is off with the body of the `{}` definition",
                            def.name.value
                        )
                    })?;
                }
            }
            // Record the definition's own (arg1 -> .. -> body) type at its name
            // region so monomorphization can recover a `let`-bound function's
            // parameter types. Zonked with this definition's naming state below.
            self.node_vars.push((def.name.region, def_type));
            Ok(def_type)
        })();

        if def.annotation.is_some() {
            self.rigid_scope.pop();
        }
        self.scopes.pop();
        result
    }

    fn flatten_rigid_scope(&self) -> HashMap<Name, Variable> {
        let mut merged = HashMap::new();
        for scope in &self.rigid_scope {
            for (name, var) in scope {
                merged.insert(name.clone(), *var);
            }
        }
        merged
    }

    // INSTANTIATION

    /// Instantiate a scheme with fresh flexible variables (rigid for
    /// annotation checking). Variable names carry Elm's pseudo-typeclass
    /// constraints: `number*`, `comparable*`, `appendable*`, `compappend*`.
    fn instantiate(&mut self, scheme: &Scheme) -> Variable {
        let mut substitutions = scheme.free.clone();
        self.type_to_variable(&scheme.tipe, &mut substitutions, false)
    }

    /// Effect-manager constraints (elm's `Type.Constrain.Module`
    /// `constrainEffects`): unify `init`/`onEffects`/`onSelfMsg` so they share
    /// one `state`, and `onEffects`/`onSelfMsg` share one `selfMsg` (and one
    /// `msg`, tied to the manager's `command`/`subscription` type). js/native
    /// don't need this — they call the entry points as boxed closures — but the
    /// monomorphizing (wasm-gc) backend must instantiate them at concrete,
    /// mutually-consistent types, or a `sendToSelf` value built at one type and
    /// received at another would be laid out inconsistently. Returns the pinned
    /// entry-point types to overwrite in the module's type map; also reports a
    /// clear error for a missing or wrong-typed manager function.
    fn constrain_effect_manager(
        &mut self,
        home: &Name,
        manager: &can::Manager,
    ) -> Vec<(Name, can::Type)> {
        use can::Type;
        let v = |n: &str| Type::Var(Name::from(n));
        let app = |m: &str, n: &str, args: Vec<Type>| {
            Type::Type(Name::from(m), Name::from(n), Rc::new(args))
        };
        let lam = |a: Type, b: Type| Type::Lambda(Rc::new(a), Rc::new(b));
        let router = app("Platform", "Router", vec![v("msg"), v("selfMsg")]);
        let task = || app("Task", "Task", vec![v("err"), v("state")]);
        let list = |t: Type| app("List", "List", vec![t]);
        let leaf = |name: &Name| Type::Type(home.clone(), name.clone(), Rc::new(vec![v("msg")]));

        let (cmd_name, sub_name) = match manager {
            can::Manager::Cmd(c) => (Some(c.clone()), None),
            can::Manager::Sub(s) => (None, Some(s.clone())),
            can::Manager::Fx(c, s) => (Some(c.clone()), Some(s.clone())),
        };

        // onEffects: Router -> [List cmds] -> [List subs] -> state -> Task err state
        let mut on_effects = lam(v("state"), task());
        if let Some(s) = &sub_name {
            on_effects = lam(list(leaf(s)), on_effects);
        }
        if let Some(c) = &cmd_name {
            on_effects = lam(list(leaf(c)), on_effects);
        }
        on_effects = lam(router.clone(), on_effects);
        let on_self = lam(router, lam(v("selfMsg"), lam(v("state"), task())));

        let templates = [
            (Name::from("init"), task()),
            (Name::from("onEffects"), on_effects),
            (Name::from("onSelfMsg"), on_self),
        ];

        // One substitution shared across the templates so `msg`/`selfMsg`/
        // `state`/`err` map to the SAME pool variables everywhere.
        let mut subst: HashMap<Name, Variable> = HashMap::new();
        let mut pinned = Vec::new();
        for (name, template) in templates {
            let scheme = match self.globals.get(&name) {
                Some(Binding::Scheme(s)) => s.clone(),
                _ => {
                    self.errors.push(Error {
                        message: format!(
                            "This `effect module` is missing a `{}` definition (an effect \
                             manager needs `init`, `onEffects`, and `onSelfMsg`).",
                            name
                        ),
                        region: Region::ZERO,
                        report: None,
                    });
                    continue;
                }
            };
            let actual = self.instantiate(&scheme);
            let expected = self.type_to_variable(&template, &mut subst, false);
            if let Err(e) = self.unify(expected, actual, Region::ZERO, || {
                format!("The `{name}` function does not have the type an effect manager requires")
            }) {
                self.errors.push(e);
                continue;
            }
            pinned.push((name, expected));
        }
        // Also require the map function(s) exist.
        for (present, fname) in [(cmd_name.is_some(), "cmdMap"), (sub_name.is_some(), "subMap")] {
            if present && !self.globals.contains_key(&Name::from(fname)) {
                self.errors.push(Error {
                    message: format!("This `effect module` is missing a `{fname}` definition."),
                    region: Region::ZERO,
                    report: None,
                });
            }
        }

        // Zonk the (now mutually-unified) templates together so the shared
        // variables get the SAME generated names in every entry point's type.
        let env_free: FxHashSet<Variable> = FxHashSet::default();
        let mut gstate = Self::fresh_generalize_state(HashSet::new());
        pinned
            .into_iter()
            .map(|(name, var)| (name, self.variable_to_type(var, &env_free, &mut gstate)))
            .collect()
    }

    fn type_to_variable(
        &mut self,
        tipe: &can::Type,
        substitutions: &mut HashMap<Name, Variable>,
        rigid: bool,
    ) -> Variable {
        // A type with no variables in it is not copied at all: see
        // `types::ClosedTypes`.
        if let Some(id) = self.pool.closed.id_of(tipe) {
            return self.pool.fresh(Content::Closed(id));
        }
        self.open_type_to_variable(tipe, substitutions, rigid)
    }

    /// `type_to_variable` for a node reached through its parent, which
    /// `ClosedTypes::id_of` has therefore already looked at.
    fn child_type_to_variable(
        &mut self,
        tipe: &can::Type,
        substitutions: &mut HashMap<Name, Variable>,
        rigid: bool,
    ) -> Variable {
        if let Some(id) = self.pool.closed.id_of_pinned(tipe) {
            return self.pool.fresh(Content::Closed(id));
        }
        self.open_type_to_variable(tipe, substitutions, rigid)
    }

    /// Build the structure of a type that does mention a variable. Whatever
    /// below it does not is handed back to the closed table.
    fn open_type_to_variable(
        &mut self,
        tipe: &can::Type,
        substitutions: &mut HashMap<Name, Variable>,
        rigid: bool,
    ) -> Variable {
        match tipe {
            can::Type::Var(name) => {
                if let Some(var) = substitutions.get(name) {
                    return *var;
                }
                // Instantiation (rigid == false) creates *fresh* variables:
                // they must not carry the scheme's variable names, or two
                // distinct instantiated variables that happen to share a
                // source name (e.g. every `a` from `a -> Promise m a`)
                // collide in the name-keyed `free`/`names` maps during
                // generalization, conflating them. Whether the collision
                // corrupts inference depended on `env_free` (a HashSet)
                // iteration order, making compilation nondeterministic.
                // Names are assigned uniquely at generalization time instead.
                let content = match (var_super(name), rigid) {
                    (Some(super_), false) => Content::FlexSuper(super_, None),
                    (Some(super_), true) => Content::RigidSuper(super_, name.clone()),
                    (None, false) => Content::FlexVar(None),
                    (None, true) => Content::RigidVar(name.clone()),
                };
                let var = self.pool.fresh(content);
                substitutions.insert(name.clone(), var);
                var
            }
            can::Type::Lambda(arg, result) => {
                let arg = self.child_type_to_variable(arg, substitutions, rigid);
                let result = self.child_type_to_variable(result, substitutions, rigid);
                self.pool.fresh(Content::Structure(FlatType::Fun(arg, result)))
            }
            can::Type::Type(home, name, args) => {
                let args = args
                    .iter()
                    .map(|a| self.child_type_to_variable(a, substitutions, rigid))
                    .collect();
                self.pool.fresh(Content::Structure(FlatType::App(
                    home.clone(),
                    name.clone(),
                    args,
                )))
            }
            can::Type::Record(fields, ext) => {
                let fields: types::Row = types::Row::new(
                    fields
                        .iter()
                        .map(|(name, t)| {
                            (name.clone(), self.child_type_to_variable(t, substitutions, rigid))
                        })
                        .collect(),
                );
                let ext = match ext {
                    Some(name) => {
                        if let Some(var) = substitutions.get(name) {
                            *var
                        } else {
                            let content = if rigid {
                                Content::RigidVar(name.clone())
                            } else {
                                Content::FlexVar(Some(name.clone()))
                            };
                            let var = self.pool.fresh(content);
                            substitutions.insert(name.clone(), var);
                            var
                        }
                    }
                    None => self.pool.fresh(Content::Structure(FlatType::EmptyRecord)),
                };
                self.pool
                    .fresh(Content::Structure(FlatType::Record(fields, ext)))
            }
            can::Type::Unit => self.pool.fresh(Content::Structure(FlatType::Unit)),
            can::Type::Tuple(a, b, c) => {
                let a = self.child_type_to_variable(a, substitutions, rigid);
                let b = self.child_type_to_variable(b, substitutions, rigid);
                let c = c
                    .as_ref()
                    .map(|c| self.child_type_to_variable(c, substitutions, rigid));
                self.pool
                    .fresh(Content::Structure(FlatType::Tuple(a, b, c)))
            }
        }
    }

    // GENERALIZATION

    /// Zonk the expression nodes recorded in `node_vars[start..]` into
    /// `node_types`, reusing `state` so their variable names match the
    /// enclosing definition's scheme (and each other). Called once per
    /// definition, right after it is generalized.
    ///
    /// The innermost generalizing scope wins: a `let`-bound polymorphic
    /// helper generalizes (and claims its own body nodes) before the outer
    /// definition zonks the remainder, so each node ends up typed relative
    /// to the tightest scope that quantifies its variables — which is what
    /// monomorphization needs to specialize that scope independently.
    fn zonk_nodes(
        &mut self,
        start: usize,
        end: usize,
        state: &mut GeneralizeState,
        env_free: &FxHashSet<Variable>,
    ) {
        if !self.want_node_types {
            return;
        }
        let slice: Vec<(Region, Variable)> = self.node_vars[start..end].to_vec();
        for (region, var) in slice {
            if self.node_types.contains_key(&region) {
                continue;
            }
            // Defer a node whose type still mentions a variable free in the
            // environment (e.g. an outer lambda parameter not yet resolved by
            // the enclosing application/annotation). Freezing it here would
            // capture that variable as a bare `Var` — for a `comparable`/
            // `appendable` parameter that later resolves to a concrete type,
            // that stale variable would drive the wrong (boxed) layout. An
            // enclosing scope, where the variable is resolved (or properly
            // quantified), zonks it instead.
            if !env_free.is_empty() {
                let mut seen = FxHashSet::default();
                if self.var_touches(var, env_free, &mut seen) {
                    continue;
                }
            }
            let tipe = self.variable_to_type(var, env_free, state);
            self.node_types.insert(region, tipe);
        }
    }

    /// Whether `var`'s structure transitively reaches any variable in `targets`.
    fn var_touches(
        &mut self,
        var: Variable,
        targets: &FxHashSet<Variable>,
        seen: &mut FxHashSet<Variable>,
    ) -> bool {
        let root = self.pool.find(var);
        if targets.contains(&root) {
            return true;
        }
        if !seen.insert(root) {
            return false;
        }
        // Nothing is inside a closed type, so there is nothing to spell out.
        if self.pool.closed_id(root).is_some() {
            return false;
        }
        if let Content::Structure(flat) = self.pool.content(root) {
            for child in types::flat_children(&flat) {
                if self.var_touches(child, targets, seen) {
                    return true;
                }
            }
        }
        false
    }

    /// Compute a definition's scheme only — no node freezing. Used for local
    /// (`let`-bound) definitions, whose nodes the enclosing top-level sweep
    /// zonks later in one consistent state (see `let_depth`).
    fn generalize_scheme(&mut self, var: Variable) -> Scheme {
        let env_free = self.env_free_vars();
        let mut state = self.seed_generalize_state(&env_free);
        let tipe = self.variable_to_type(var, &env_free, &mut state);
        self.zonk_name_counter = state.counter;
        Scheme {
            tipe,
            free: state.free,
        }
    }

    /// Build a fresh `GeneralizeState` for generalizing a definition: reserve
    /// enclosing annotated definitions' rigid names, then seed the already-named
    /// free variables so anonymous name generation skips them.
    fn seed_generalize_state(&mut self, env_free: &FxHashSet<Variable>) -> GeneralizeState {
        // Reserve enclosing annotated definitions' rigid variable names so this
        // (inner) definition's freshly-generated names never collide with them.
        let mut reserved = std::collections::HashSet::new();
        for scope in &self.rigid_scope {
            for name in scope.keys() {
                reserved.insert(name.clone());
            }
        }
        let mut state = GeneralizeState {
            names: FxHashMap::default(),
            free: HashMap::new(),
            memo: FxHashMap::default(),
            counter: self.zonk_name_counter,
            reserved,
        };
        // Reserve the names of already-named free variables (rigids and
        // named flexes) up front. `instantiate` keys its substitution map by
        // name, so a *quantified* variable must never be given the same name
        // as a free variable — otherwise instantiation would conflate them.
        // Named free vars keep a fixed name regardless of traversal order, so
        // seeding them here forces the anonymous name generator to skip those
        // names. (Seeding `free` too, since `variable_to_type` returns early
        // on an already-named var and would otherwise not record it as free.)
        //
        // Two *distinct* free variables can carry the same stored name — e.g.
        // two separate instantiations of `List.head : List a -> Maybe a` both
        // leave their element as `FlexVar(Some("a"))`. `state.free` is keyed by
        // name, so seeding them naively would collapse both onto one live var
        // and conflate them at instantiation (a `List Char` element and a
        // `List Token` element becoming the same variable). Give each distinct
        // root its own name, and process in a deterministic order so the naming
        // does not depend on `HashSet` iteration order.
        let mut seeds: Vec<Variable> = env_free.iter().copied().collect();
        seeds.sort_unstable();
        for root in seeds {
            if let Some(mut name) = self.pool.variable_name(root) {
                let orig = name.clone();
                while state.free.contains_key(&name) {
                    name = Name::from(format!("{}_", name));
                }
                // Write a collision rename BACK to the variable: a later
                // state re-reads the stored name, and a stale one would
                // name the same variable differently across states.
                if name != orig {
                    let renamed = match self.pool.content(root) {
                        Content::RigidVar(_) => Content::RigidVar(name.clone()),
                        Content::FlexVar(Some(_)) => Content::FlexVar(Some(name.clone())),
                        Content::RigidSuper(sup, _) => Content::RigidSuper(sup.clone(), name.clone()),
                        c => c.clone(),
                    };
                    self.pool.set_content(root, renamed);
                }
                state.names.insert(root, name.clone());
                state.free.insert(name, root);
            }
        }
        state
    }

    /// Generalize a definition's inferred type and, with the very same
    /// naming state, zonk the body expressions recorded in `start..end`.
    /// Sharing the state is what makes a subexpression's captured type use
    /// the same variable names as the function's scheme.
    fn generalize_and_zonk(
        &mut self,
        var: Variable,
        start: usize,
        end: usize,
        name_region: Region,
    ) -> Scheme {
        let env_free = self.env_free_vars();
        let mut state = self.seed_generalize_state(&env_free);
        let tipe = self.variable_to_type(var, &env_free, &mut state);
        // Record the definition's own type at its name region NOW, in this
        // state's (scheme-consistent) names, exempt from deferral. The name
        // node often touches enclosing unresolved variables and would defer to
        // an enclosing state — which, zonking after later unifications merged
        // variables, names them differently than this scheme and this body's
        // frozen nodes. Monomorphization matches the name-node type against
        // body node types BY NAME, so the two views must agree: a poly local
        // whose name node says `{ b | … }` while its body says `{ d | … }` is
        // judged monomorphic (the enclosing subst closes b) yet its body rows
        // (d) never close — an open-row record laid out with only its named
        // fields, read against the concrete record at wrong offsets
        // (advanced-grid's Filters helper crashed exactly so).
        self.node_types.entry(name_region).or_insert_with(|| tipe.clone());
        self.zonk_nodes(start, end, &mut state, &env_free);
        self.zonk_name_counter = state.counter;
        Scheme {
            tipe,
            free: state.free,
        }
    }

    /// A fresh naming state for zonking annotated definitions, whose body
    /// nodes already resolve to the annotation's rigid variables (so their
    /// names are fixed and need no shared counter). `reserved` carries the
    /// annotation's own type-variable names so anonymous names generated for
    /// inner `let`-bound helpers never collide with them.
    fn fresh_generalize_state(reserved: std::collections::HashSet<Name>) -> GeneralizeState {
        GeneralizeState {
            names: FxHashMap::default(),
            free: HashMap::new(),
            memo: FxHashMap::default(),
            counter: 0,
            reserved,
        }
    }

    /// Collect every type-variable name mentioned in a type (for reserving an
    /// annotation's rigid names during zonking).
    fn collect_tyvar_names(tipe: &can::Type, out: &mut std::collections::HashSet<Name>) {
        use can::Type::*;
        match tipe {
            Var(n) => {
                out.insert(n.clone());
            }
            Lambda(a, b) => {
                Self::collect_tyvar_names(a, out);
                Self::collect_tyvar_names(b, out);
            }
            Tuple(a, b, c) => {
                Self::collect_tyvar_names(a, out);
                Self::collect_tyvar_names(b, out);
                if let Some(c) = c {
                    Self::collect_tyvar_names(c, out);
                }
            }
            Type(_, _, args) => {
                for a in args.iter() {
                    Self::collect_tyvar_names(a, out);
                }
            }
            Record(fields, ext) => {
                for (_, t) in fields.iter() {
                    Self::collect_tyvar_names(t, out);
                }
                if let Some(n) = ext {
                    out.insert(n.clone());
                }
            }
            Unit => {}
        }
    }

    fn variable_to_type(
        &mut self,
        var: Variable,
        env_free: &FxHashSet<Variable>,
        state: &mut GeneralizeState,
    ) -> can::Type {
        let root = self.pool.find(var);
        if let Some(name) = state.names.get(&root) {
            return can::Type::Var(name.clone());
        }
        // A structural type already resolved in this scheme is shared, not
        // rebuilt (see `GeneralizeState::memo`). Variable arms are not memoized
        // here — they pin their name in `state.names` and so hit the early
        // return above on re-visit.
        if let Some(t) = state.memo.get(&root) {
            return t.clone();
        }
        // A closed type that nobody spelled out is already a type, and the
        // one this would rebuild node by node.
        if let Some(id) = self.pool.closed_id(root) {
            return self.pool.closed.type_of(id);
        }
        let content = self.pool.content(root);
        let structural = matches!(content, Content::Structure(_));
        let result = match content {
            Content::Structure(flat) => match flat {
                FlatType::App(home, name, args) => can::Type::Type(
                    home,
                    name,
                    Rc::new(
                        args.iter()
                            .map(|&a| self.variable_to_type(a, env_free, state))
                            .collect(),
                    ),
                ),
                FlatType::Fun(arg, result) => can::Type::Lambda(
                    Rc::new(self.variable_to_type(arg, env_free, state)),
                    Rc::new(self.variable_to_type(result, env_free, state)),
                ),
                FlatType::EmptyRecord => can::Type::Record(Rc::new(vec![]), None),
                FlatType::Record(..) => {
                    let (fields, ext) = self.pool.gather_fields(root);
                    let fields = fields
                        .iter()
                        .map(|(name, v)| (name.clone(), self.variable_to_type(*v, env_free, state)))
                        .collect();
                    let ext = match self.pool.content(ext) {
                        Content::Structure(FlatType::EmptyRecord) => None,
                        _ => match self.variable_to_type(ext, env_free, state) {
                            can::Type::Var(name) => Some(name),
                            _ => None,
                        },
                    };
                    can::Type::Record(Rc::new(fields), ext)
                }
                FlatType::Unit => can::Type::Unit,
                FlatType::Tuple(a, b, c) => can::Type::Tuple(
                    Rc::new(self.variable_to_type(a, env_free, state)),
                    Rc::new(self.variable_to_type(b, env_free, state)),
                    c.map(|c| Rc::new(self.variable_to_type(c, env_free, state))),
                ),
            },
            content => {
                let name = state.fresh_name(root, &content);
                // Pin the chosen name on the variable itself: a node deferred
                // past this generalization is zonked later by an enclosing
                // scope in a FRESH naming state, and monomorphization matches
                // an inner definition's scheme against node types BY NAME — an
                // anonymous variable renamed by the outer state would miss the
                // substitution and specialize at a bare type variable.
                match &content {
                    Content::FlexVar(None) => {
                        self.pool
                            .set_content(root, Content::FlexVar(Some(name.clone())));
                    }
                    Content::FlexSuper(s, None) => {
                        self.pool
                            .set_content(root, Content::FlexSuper(*s, Some(name.clone())));
                    }
                    _ => {}
                }
                if env_free.contains(&root) {
                    state.free.insert(name.clone(), root);
                }
                state.names.insert(root, name.clone());
                can::Type::Var(name)
            }
        };
        if structural {
            state.memo.insert(root, result.clone());
        }
        result
    }


    /// `Reporting.Error.Type.Category` — what kind of thing an expression is,
    /// which decides how a report describes the type it found.
    fn func_name(&self, func: &can::Expr) -> TMaybeName {
        func_name(func, self.operator_refs)
    }

    fn category_of(&self, expr: &can::Expr) -> TCategory {
        use can::Expr_::*;
        match &expr.value {
            Str(_) => TCategory::String,
            Chr(_) => TCategory::Char,
            Int(_) => TCategory::Number,
            Float(_) => TCategory::Float,
            List(_) => TCategory::List,
            Unit => TCategory::Unit,
            Tuple(..) => TCategory::Tuple,
            Record(_) | Update(..) => TCategory::Record,
            Lambda(..) => TCategory::Lambda,
            If(..) => TCategory::If,
            Case(..) => TCategory::Case,
            Accessor(field) => TCategory::Accessor(field.to_string()),
            Access(_, field) => TCategory::Access(field.value.to_string()),
            VarTopLevel(_) | VarForeign(..) if self.operator_refs.contains_key(&expr.region) => {
                TCategory::Operator(self.operator_refs[&expr.region].to_string())
            }
            VarLocal(name) | VarTopLevel(name) => TCategory::Local(name.to_string()),
            VarForeign(_, name) => TCategory::Foreign(name.to_string()),
            VarCtor(_, _, ctor) => TCategory::Foreign(ctor.name.to_string()),
            Call(func, _) => TCategory::CallResult(self.func_name(func)),
            Binop(op, ..) => TCategory::CallResult(TMaybeName::OpName(op.to_string())),
            Negate(_) => TCategory::Number,
            Let(_, body) => self.category_of(body),
            Shader(_) => TCategory::Unit,
        }
    }


    /// Check an annotated definition's body against the annotation's result
    /// type. elm pushes the expectation *into* an `if`/`case` so each branch is
    /// blamed individually ("the 2nd branch of this `case` expression") rather
    /// than the whole expression.
    fn check_annotated_body(
        &mut self,
        body: &can::Expr,
        expected: Variable,
        name: &Name,
        arity: usize,
    ) -> Infer<Variable> {
        match &body.value {
            can::Expr_::If(branches, otherwise) => {
                let bool_type = self.app("Basics", "Bool", vec![]);
                for (index, (condition, branch)) in branches.iter().enumerate() {
                    let cond_var = self.infer_expr(condition)?;
                    self.unify_expr(
                        bool_type,
                        cond_var,
                        condition.region,
                        self.category_of(condition),
                        Expect::Context(body.region, TContext::IfCondition),
                    )?;
                    let branch_var = self.infer_expr(branch)?;
                    self.unify_expr(
                        expected,
                        branch_var,
                        branch.region,
                        self.category_of(branch),
                        Expect::Annotation(
                            name.clone(),
                            arity,
                            TSubContext::TypedIfBranch(index + 1),
                        ),
                    )?;
                }
                let else_var = self.infer_expr(otherwise)?;
                self.unify_expr(
                    expected,
                    else_var,
                    otherwise.region,
                    self.category_of(otherwise),
                    Expect::Annotation(
                        name.clone(),
                        arity,
                        TSubContext::TypedIfBranch(branches.len() + 1),
                    ),
                )?;
                Ok(expected)
            }
            can::Expr_::Case(scrutinee, branches) => {
                let scrutinee_var = self.infer_expr(scrutinee)?;
                for (index, (pattern, branch)) in branches.iter().enumerate() {
                    self.scopes.push(HashMap::new());
                    let result = (|this: &mut Self| {
                        let pattern_var = this.infer_pattern(pattern)?;
                        this.unify_pattern(
                            scrutinee_var,
                            pattern_var,
                            pattern,
                            body.region,
                            TPContext::PCaseMatch(index + 1),
                        )?;
                        let branch_var = this.infer_expr(branch)?;
                        this.unify_expr(
                            expected,
                            branch_var,
                            branch.region,
                            this.category_of(branch),
                            Expect::Annotation(
                                name.clone(),
                                arity,
                                TSubContext::TypedCaseBranch(index + 1),
                            ),
                        )
                    })(self);
                    self.scopes.pop();
                    result?;
                }
                Ok(expected)
            }
            // The annotation describes the `let`'s body, not the whole `let`,
            // so push the expectation past the declarations onto it.
            can::Expr_::Let(decls, inner) => {
                self.scopes.push(HashMap::new());
                self.let_depth += 1;
                let result = (|this: &mut Self| {
                    this.bind_let_decls(decls)?;
                    this.check_annotated_body(inner, expected, name, arity)
                })(self);
                self.let_depth -= 1;
                self.scopes.pop();
                result
            }
            _ => {
                let body_var = self.infer_expr(body)?;
                self.unify_expr(
                    expected,
                    body_var,
                    body.region,
                    self.category_of(body),
                    Expect::Annotation(name.clone(), arity, TSubContext::TypedBody),
                )?;
                Ok(expected)
            }
        }
    }


    /// Split a function type into (parameter, result). If it is not (yet) known
    /// to be a function, invent the two halves and tie them to it, so the
    /// caller can constrain the parts independently.
    fn peel_arrow(&mut self, func: Variable) -> (Variable, Variable) {
        let root = self.pool.find(func);
        if let Content::Structure(FlatType::Fun(arg, result)) = self.pool.content(root) {
            return (arg, result);
        }
        // Not reached: every caller runs `extend_arrows` first and reports its
        // failure. Unconstrained variables keep a slip here from cascading.
        (self.pool.fresh_var(), self.pool.fresh_var())
    }

    /// Make `func` a function of at least `count` arguments, the way elm
    /// unifies a call's function with `a -> b -> … -> result` before it looks
    /// at a single argument. Only a type still open at its end can grow: for
    /// `identity "x" 2` this turns `a -> a` into `(b -> c) -> b -> c`, and the
    /// string then fails as the first argument. Anything else is an error for
    /// the caller to report — it must not be dropped, or the extra arguments
    /// are checked against nothing at all and the call is accepted.
    fn extend_arrows(&mut self, func: Variable, count: usize) -> Result<(), ()> {
        let mut arity = 0;
        let mut end = func;
        loop {
            let root = self.pool.find(end);
            match self.pool.content(root) {
                Content::Structure(FlatType::Fun(_, result)) => {
                    arity += 1;
                    end = result;
                }
                _ => break,
            }
        }
        if arity >= count {
            return Ok(());
        }
        let mut chain = self.pool.fresh_var();
        for _ in arity..count {
            let arg = self.pool.fresh_var();
            chain = self.pool.fresh(Content::Structure(FlatType::Fun(arg, chain)));
        }
        self.pool.unify(end, chain).map_err(|_| ())
    }


    /// How many arrows a type has at the top level.
    fn arrow_arity(&mut self, var: Variable) -> usize {
        let mut count = 0;
        let mut current = var;
        loop {
            let root = self.pool.find(current);
            match self.pool.content(root) {
                Content::Structure(FlatType::Fun(_, result)) => {
                    count += 1;
                    current = result;
                }
                _ => return count,
            }
        }
    }

    /// Whether the type is concrete enough to say a call passes too many
    /// arguments — an unresolved variable could still turn out to be a
    /// function of any arity. A constrained one (`number`, `comparable`,
    /// `appendable`) could not: no function is any of those, so `negate 1 2`
    /// has one argument too many however `number` is later resolved.
    fn is_known_function(&mut self, var: Variable) -> bool {
        let mut current = var;
        loop {
            let root = self.pool.find(current);
            match self.pool.content(root) {
                Content::Structure(FlatType::Fun(_, result)) => current = result,
                Content::FlexVar(_) | Content::Error => return false,
                _ => return true,
            }
        }
    }


    /// Unify a pattern against what it must match, with the information
    /// `Reporting.Error.Type.toPatternReport` needs.
    fn unify_pattern(
        &mut self,
        expected: Variable,
        actual: Variable,
        pattern: &can::Pattern,
        region: Region,
        context: TPContext,
    ) -> Infer<()> {
        match self.pool.unify(expected, actual) {
            Ok(()) => Ok(()),
            Err(_) => {
                let mut names = types::ErrorTypeNames::new();
                let actual_type = self.pool.to_error_type(actual, &mut names);
                let expected_type = self.pool.to_error_type(expected, &mut names);
                self.pool.set_content(expected, Content::Error);
                self.pool.set_content(actual, Content::Error);
                let report = crate::reporting::type_error::to_pattern_report(
                    pattern.region,
                    &pattern_category(pattern),
                    &actual_type,
                    &TPExpected::PFromContext(region, context, expected_type),
                );
                self.errors.push(Error {
                    message: String::new(),
                    region: pattern.region,
                    report: Some(report),
                });
                Ok(())
            }
        }
    }


    /// Type-check a `let`'s declarations and bind them in the current scope.
    /// Shared by ordinary `let` inference and by the annotated-body checker,
    /// which pushes the annotation's expectation past the declarations onto the
    /// `let`'s body — the expression the annotation actually describes.
    fn bind_let_decls(&mut self, decls: &[can::LetDecl]) -> Infer<()> {
            for decl in decls {
                match decl {
                    can::LetDecl::Def(def) => {
                        let scheme = self.check_def(def)?;
                        self.bind_local(
                            def.name.value.clone(),
                            Binding::Scheme(scheme),
                        );
                    }
                    can::LetDecl::Recursive(defs) => {
                        self.check_recursive_defs(defs, |checker, name, binding| {
                            checker.bind_local(name, binding);
                        })?;
                    }
                    can::LetDecl::Destruct(pattern, value) => {
                        let value_var = self.infer_expr(value)?;
                        let pattern_var = self.infer_pattern(pattern)?;
                        self.unify(pattern_var, value_var, pattern.region, || {
                            "This destructuring pattern does not match the value"
                                .to_string()
                        })?;
                    }
                }
            }
        Ok(())
    }

    // UNIFICATION WRAPPER

    fn unify(
        &mut self,
        expected: Variable,
        actual: Variable,
        region: Region,
        context: impl FnOnce() -> String,
    ) -> Infer<()> {
        match self.pool.unify(expected, actual) {
            Ok(()) => Ok(()),
            Err(_) => {
                // Re-render both sides from clean copies for the message
                // (unification may have partially merged them).
                let expected_str = self.pool.render(expected);
                let actual_str = self.pool.render(actual);
                self.pool.set_content(expected, Content::Error);
                self.pool.set_content(actual, Content::Error);
                Err(Error::plain(
                    format!(
                        "{}.\n\nI needed:\n\n    {}\n\nBut I found:\n\n    {}",
                        context(),
                        expected_str,
                        actual_str
                    ),
                    region,
                ))
            }
        }
    }

    /// Unify with the information `Reporting.Error.Type` needs: what the actual
    /// expression *is* (its category) and where the expectation came from. A
    /// failure renders exactly as `elm make` renders it.
    fn unify_expr(
        &mut self,
        expected: Variable,
        actual: Variable,
        actual_region: Region,
        category: TCategory,
        expect: Expect,
    ) -> Infer<()> {
        match self.pool.unify(expected, actual) {
            Ok(()) => Ok(()),
            Err(_) => {
                let mut names = types::ErrorTypeNames::new();
                // Snapshot the *actual* side first so its unnamed variables get
                // the earlier letters, as elm's naming does.
                let actual_type = self.pool.to_error_type(actual, &mut names);
                let expected_type = self.pool.to_error_type(expected, &mut names);
                self.pool.set_content(expected, Content::Error);
                self.pool.set_content(actual, Content::Error);
                let expected = match expect {
                    Expect::Annotation(name, arity, sub) => {
                        TExpected::FromAnnotation(name.to_string(), arity, sub, expected_type)
                    }
                    Expect::Context(region, context) => {
                        TExpected::FromContext(region, context, expected_type)
                    }
                };
                let report = crate::reporting::type_error::to_expr_report(
                    actual_region,
                    &category,
                    &actual_type,
                    &expected,
                );
                // Both variables are now `Error`, which absorbs every later
                // unification, so inference can carry on and report the rest of
                // the definition's problems — as elm's solver does. Returning
                // here instead would hide all but the first.
                self.errors.push(Error {
                    message: String::new(),
                    region: actual_region,
                    report: Some(report),
                });
                Ok(())
            }
        }
    }

    // PATTERNS

    /// Infer the type of a pattern, binding its variables monomorphically
    /// in the current scope.
    fn infer_pattern(&mut self, pattern: &can::Pattern) -> Infer<Variable> {
        use can::Pattern_::*;
        match &pattern.value {
            Anything => Ok(self.pool.fresh_var()),
            Var(name) => {
                let var = self.pool.fresh_var();
                self.bind_local(name.clone(), Binding::Mono(var));
                Ok(var)
            }
            Alias(inner, name) => {
                let var = self.infer_pattern(inner)?;
                self.bind_local(name.value.clone(), Binding::Mono(var));
                Ok(var)
            }
            Unit => Ok(self.pool.fresh(Content::Structure(FlatType::Unit))),
            Chr(_) => Ok(self.app("Char", "Char", vec![])),
            Str(_) => Ok(self.app("String", "String", vec![])),
            Int(_) => Ok(self.pool.fresh(Content::FlexSuper(Super::Number, None))),
            Tuple(a, b, rest) => {
                let a = self.infer_pattern(a)?;
                let b = self.infer_pattern(b)?;
                let c = match rest.first() {
                    Some(p) => Some(self.infer_pattern(p)?),
                    None => None,
                };
                Ok(self.pool.fresh(Content::Structure(FlatType::Tuple(a, b, c))))
            }
            List(items) => {
                let elem = self.pool.fresh_var();
                for item in items {
                    let item_var = self.infer_pattern(item)?;
                    self.unify(elem, item_var, item.region, || {
                        "All entries of a list pattern must have the same type".to_string()
                    })?;
                }
                Ok(self.app("List", "List", vec![elem]))
            }
            Cons(head, tail) => {
                let head_var = self.infer_pattern(head)?;
                let list_var = self.app("List", "List", vec![head_var]);
                let tail_var = self.infer_pattern(tail)?;
                self.unify(list_var, tail_var, tail.region, || {
                    "The tail of a `::` pattern must be a list of the head's type".to_string()
                })?;
                Ok(list_var)
            }
            Record(fields) => {
                let mut field_types = std::collections::BTreeMap::new();
                for field in fields {
                    let var = self.pool.fresh_var();
                    self.bind_local(field.value.clone(), Binding::Mono(var));
                    field_types.insert(field.value.clone(), var);
                }
                let ext = self.pool.fresh_var();
                Ok(self
                    .pool
                    .fresh(Content::Structure(FlatType::Record(types::Row::new(field_types), ext))))
            }
            Ctor(home, union_name, ctor, args) => {
                let (result_var, arg_vars) =
                    self.instantiate_ctor(home, union_name, &ctor.name, pattern.region)?;
                debug_assert_eq!(arg_vars.len(), args.len());
                for (arg_pattern, expected) in args.iter().zip(arg_vars) {
                    let actual = self.infer_pattern(arg_pattern)?;
                    self.unify(expected, actual, arg_pattern.region, || {
                        format!("This argument to the `{}` pattern", ctor.name)
                    })?;
                }
                Ok(result_var)
            }
        }
    }

    /// A union's parameters and constructors, wherever it is declared: built
    /// in, in this module, or in one it can see — in that order, so a builtin
    /// stands in for its own source.
    ///
    /// Found on first use and kept. Copying every union out of every
    /// interface before checking anything cost each module the whole
    /// project's worth of unions to use a handful.
    fn union_info(&mut self, home: &Name, union_name: &Name) -> Option<&UnionInfo> {
        let key = (home.clone(), union_name.clone());
        if !self.unions.contains_key(&key) {
            let from = |union: &can::Union| UnionInfo {
                vars: union.vars.clone(),
                ctor_args: union.ctors.iter().map(|c| (c.name.clone(), c.args.clone())).collect(),
            };
            let info = match builtins::lookup_ctor_by_union(home.as_str(), union_name.as_str()) {
                Some(union) => UnionInfo {
                    vars: union.vars.iter().map(|v| Name::from(*v)).collect(),
                    ctor_args: union
                        .ctors
                        .iter()
                        .map(|(name, args)| {
                            (
                                Name::from(*name),
                                args.iter().map(|a| builtins::parse_signature(a)).collect(),
                            )
                        })
                        .collect(),
                },
                None if *home == self.module_name => {
                    from(self.own_unions.iter().find(|union| union.name == *union_name)?)
                }
                None => from(self.interfaces.get(home)?.unions.get(union_name)?),
            };
            self.unions.insert(key.clone(), info);
        }
        self.unions.get(&key)
    }

    /// Instantiate a constructor: returns (result type, argument types).
    fn instantiate_ctor(
        &mut self,
        home: &Name,
        union_name: &Name,
        ctor_name: &Name,
        region: Region,
    ) -> Infer<(Variable, Vec<Variable>)> {
        let info = self.union_info(home, union_name).ok_or_else(|| Error {
            message: format!("I cannot find the `{}` type.", union_name),
            region,
            report: None,
        })?;
        let vars = info.vars.clone();
        let arg_types = info.ctor_args.get(ctor_name).cloned().ok_or_else(|| Error {
            message: format!("The `{}` type has no `{}` constructor.", union_name, ctor_name),
            region,
            report: None,
        })?;

        let mut substitutions: HashMap<Name, Variable> = HashMap::new();
        let union_args: Vec<Variable> = vars
            .iter()
            .map(|v| {
                let var = self.pool.fresh_var();
                substitutions.insert(v.clone(), var);
                var
            })
            .collect();
        let arg_vars = arg_types
            .iter()
            .map(|t| self.type_to_variable(t, &mut substitutions, false))
            .collect();
        let result = self.pool.fresh(Content::Structure(FlatType::App(
            home.clone(),
            union_name.clone(),
            union_args,
        )));
        Ok((result, arg_vars))
    }

    /// The type of the function behind a binary operator: a builtin, the
    /// current module's own operator, or one from an imported interface.
    fn binop_function_type(
        &mut self,
        op: &Name,
        home: &Name,
        function: &Name,
                region: Region,
    ) -> Infer<Variable> {
        if let Some(value) = builtins::lookup_value(home.as_str(), function.as_str()) {
            let tipe = builtins::parse_signature(value.signature);
            return Ok(self.instantiate(&Scheme::closed(tipe)));
        }
        if home == &self.module_name {
            if let Some(binding) = self.globals.get(function).cloned() {
                return Ok(match binding {
                    Binding::Mono(var) => var,
                    Binding::Scheme(scheme) => self.instantiate(&scheme),
                });
            }
        }
        if let Some(interface) = self.interfaces.get(home) {
            if let Some(tipe) = interface
                .binops
                .get(op)
                .and_then(|def| def.tipe.clone())
                .or_else(|| interface.values.get(function).cloned())
            {
                return Ok(self.instantiate(&Scheme::closed(tipe)));
            }
        }
        Err(Error {
            message: format!("I cannot find the function behind the `{}` operator.", op),
            region,
            report: None,
        })
    }

    fn app(&mut self, home: &str, name: &str, args: Vec<Variable>) -> Variable {
        self.pool.fresh(Content::Structure(FlatType::App(
            Name::from(home),
            Name::from(name),
            args,
        )))
    }

    /// Whether a variable resolved to `Int`, `Float`, `Char` or `String` —
    /// the types JavaScript's own `<` orders the way `_Utils_cmp` does.
    fn is_scalar(&mut self, var: Variable, equality: bool) -> bool {
        let root = self.pool.find(var);
        match self.pool.content(root) {
            Content::Structure(FlatType::App(home, name, args)) => {
                args.is_empty()
                    && match (home.as_str(), name.as_str()) {
                        ("Basics", "Int") | ("Basics", "Float") | ("String", "String") => true,
                        // A Char is a `String` object in the generated code:
                        // `<` reads through it, and there is one object for
                        // each Char (`_Utils_chr`), so `===` compares them.
                        ("Char", "Char") => true,
                        ("Basics", "Bool") => equality,
                        _ => false,
                    }
            }
            _ => false,
        }
    }

    // EXPRESSIONS

    fn infer_expr(&mut self, expr: &can::Expr) -> Infer<Variable> {
        let var = self.infer_expr_inner(expr)?;
        // Record for monomorphization; zonked later with the enclosing
        // definition's naming state so variable names line up.
        if self.want_node_types {
            self.node_vars.push((expr.region, var));
        }
        Ok(var)
    }

    fn infer_expr_inner(&mut self, expr: &can::Expr) -> Infer<Variable> {
        use can::Expr_::*;
        let region = expr.region;
        match &expr.value {
            Chr(_) => Ok(self.app("Char", "Char", vec![])),
            Str(_) => Ok(self.app("String", "String", vec![])),
            Int(_) => Ok(self.pool.fresh(Content::FlexSuper(Super::Number, None))),
            Float(_) => Ok(self.app("Basics", "Float", vec![])),
            VarLocal(name) | VarTopLevel(name) => {
                let binding = self.lookup(name).cloned().ok_or_else(|| Error {
                    message: format!("I cannot find a `{}` variable.", name),
                    region,
                    report: None,
                })?;
                Ok(match binding {
                    Binding::Mono(var) => var,
                    Binding::Scheme(scheme) => self.instantiate(&scheme),
                })
            }
            VarForeign(module, name) => {
                // Kernel values are trusted: they get a fresh flexible type.
                if module.as_str().starts_with("Elm.Kernel.") {
                    return Ok(self.pool.fresh_var());
                }
                let tipe = match builtins::lookup_value(module.as_str(), name.as_str()) {
                    Some(value) => builtins::parse_signature(value.signature),
                    None => self
                        .interfaces
                        .get(module)
                        .and_then(|interface| {
                            interface.values.get(name).cloned().or_else(|| {
                                // The function behind an exposed operator
                                // (e.g. Parser.Advanced.keeper) need not be
                                // exposed itself.
                                interface
                                    .binops
                                    .values()
                                    .find(|def| def.function == *name)
                                    .and_then(|def| def.tipe.clone())
                            })
                        })
                        .ok_or_else(|| Error {
                            message: format!("I cannot find `{}.{}`.", module, name),
                            region,
                            report: None,
                        })?,
                };
                Ok(self.instantiate(&Scheme::closed(tipe)))
            }
            VarCtor(home, union_name, ctor) => {
                let (result, args) =
                    self.instantiate_ctor(home, union_name, &ctor.name, region)?;
                let mut tipe = result;
                for arg in args.into_iter().rev() {
                    tipe = self.pool.fresh(Content::Structure(FlatType::Fun(arg, tipe)));
                }
                Ok(tipe)
            }
            List(items) => {
                let elem = self.pool.fresh_var();
                for (index, item) in items.iter().enumerate() {
                    let item_var = self.infer_expr(item)?;
                    self.unify_expr(
                        elem,
                        item_var,
                        item.region,
                        self.category_of(item),
                        Expect::Context(region, TContext::ListEntry(index + 1)),
                    )?;
                }
                Ok(self.app("List", "List", vec![elem]))
            }
            Negate(inner) => {
                let inner_var = self.infer_expr(inner)?;
                let number = self.pool.fresh(Content::FlexSuper(Super::Number, None));
                self.unify_expr(
                    number,
                    inner_var,
                    inner.region,
                    self.category_of(inner),
                    Expect::Context(region, TContext::Negate),
                )?;
                Ok(number)
            }
            Binop(op, home, function, left, right) => {
                // elm blames one operand at a time, so peel the operator's own
                // type rather than unifying a whole `l -> r -> res` against it:
                // that lets a failure say which side is at fault.
                let func_var = self.binop_function_type(op, home, function, region)?;
                if self.extend_arrows(func_var, 2).is_err() {
                    return Err(Error {
                        message: format!("The ({op}) operator is not a function of two arguments."),
                        region,
                        report: None,
                    });
                }
                let (left_param, rest) = self.peel_arrow(func_var);
                let (right_param, result) = self.peel_arrow(rest);
                let left_var = self.infer_expr(left)?;
                match op.as_str() {
                    "<" | ">" | "<=" | ">=" => self.comparisons.push((region, left_var, false)),
                    "==" | "/=" => self.comparisons.push((region, left_var, true)),
                    _ => {}
                }
                self.unify_expr(
                    left_param,
                    left_var,
                    left.region,
                    self.category_of(left),
                    Expect::Context(region, TContext::OpLeft(op.to_string())),
                )?;
                let right_var = self.infer_expr(right)?;
                self.unify_expr(
                    right_param,
                    right_var,
                    right.region,
                    self.category_of(right),
                    Expect::Context(region, TContext::OpRight(op.to_string())),
                )?;
                Ok(result)
            }
            Lambda(args, body) => {
                self.scopes.push(HashMap::new());
                let result = (|| {
                    let mut arg_vars = Vec::new();
                    for arg in args {
                        arg_vars.push(self.infer_pattern(arg)?);
                    }
                    let body_var = self.infer_expr(body)?;
                    let mut tipe = body_var;
                    for arg in arg_vars.into_iter().rev() {
                        tipe = self.pool.fresh(Content::Structure(FlatType::Fun(arg, tipe)));
                    }
                    Ok(tipe)
                })();
                self.scopes.pop();
                result
            }
            Call(func, args) => {
                // Check the arguments left to right against the function's own
                // parameter types, as elm does, so a failure can name which
                // argument is wrong instead of blaming the whole call.
                let func_var = self.infer_expr(func)?;
                let name = self.func_name(func);
                let arity = self.arrow_arity(func_var);
                // Too many arguments for a type that cannot grow is elm's
                // TOO MANY ARGS. One that can grow (it ends in an open
                // variable) is grown now, so each argument below has a
                // parameter to be checked against.
                if arity < args.len()
                    && (self.is_known_function(func_var)
                        || self.extend_arrows(func_var, args.len()).is_err())
                {
                    let mut names = types::ErrorTypeNames::new();
                    let actual_type = self.pool.to_error_type(func_var, &mut names);
                    let report = crate::reporting::type_error::to_expr_report(
                        func.region,
                        &self.category_of(func),
                        &actual_type,
                        &TExpected::FromContext(
                            region,
                            TContext::CallArity(name, args.len()),
                            actual_type.clone(),
                        ),
                    );
                    return Err(Error {
                        message: String::new(),
                        region: func.region,
                        report: Some(report),
                    });
                }
                let mut remaining = func_var;
                for (index, arg) in args.iter().enumerate() {
                    let (param, result) = self.peel_arrow(remaining);
                    let arg_var = self.infer_expr(arg)?;
                    self.unify_expr(
                        param,
                        arg_var,
                        arg.region,
                        self.category_of(arg),
                        Expect::Context(region, TContext::CallArg(name.clone(), index + 1)),
                    )?;
                    remaining = result;
                }
                Ok(remaining)
            }
            If(branches, otherwise) => {
                let result = self.pool.fresh_var();
                let bool_type = self.app("Basics", "Bool", vec![]);
                for (condition, branch) in branches {
                    let cond_var = self.infer_expr(condition)?;
                    self.unify(bool_type, cond_var, condition.region, || {
                        "This `if` condition must be a Bool".to_string()
                    })?;
                    let branch_var = self.infer_expr(branch)?;
                    self.unify(result, branch_var, branch.region, || {
                        "All branches of this `if` must have the same type".to_string()
                    })?;
                }
                let else_var = self.infer_expr(otherwise)?;
                self.unify(result, else_var, otherwise.region, || {
                    "All branches of this `if` must have the same type".to_string()
                })?;
                Ok(result)
            }
            Let(decls, body) => {
                self.scopes.push(HashMap::new());
                self.let_depth += 1;
                let result = (|| {
                    self.bind_let_decls(decls)?;
                    self.infer_expr(body)
                })();
                self.let_depth -= 1;
                self.scopes.pop();
                result
            }
            Case(scrutinee, branches) => {
                let scrutinee_var = self.infer_expr(scrutinee)?;
                let result = self.pool.fresh_var();
                for (index, (pattern, branch)) in branches.iter().enumerate() {
                    self.scopes.push(HashMap::new());
                    let branch_result = (|| {
                        let pattern_var = self.infer_pattern(pattern)?;
                        self.unify_pattern(
                            scrutinee_var,
                            pattern_var,
                            pattern,
                            region,
                            TPContext::PCaseMatch(index + 1),
                        )?;
                        let branch_var = self.infer_expr(branch)?;
                        self.unify_expr(
                            result,
                            branch_var,
                            branch.region,
                            self.category_of(branch),
                            Expect::Context(region, TContext::CaseBranch(index + 1)),
                        )
                    })();
                    self.scopes.pop();
                    branch_result?;
                }
                Ok(result)
            }
            Accessor(field) => {
                let field_var = self.pool.fresh_var();
                let ext = self.pool.fresh_var();
                let mut fields = std::collections::BTreeMap::new();
                fields.insert(field.clone(), field_var);
                let record = self
                    .pool
                    .fresh(Content::Structure(FlatType::Record(types::Row::new(fields), ext)));
                Ok(self
                    .pool
                    .fresh(Content::Structure(FlatType::Fun(record, field_var))))
            }
            Access(record, field) => {
                let record_var = self.infer_expr(record)?;
                // A record whose fields are already known has the answer in
                // it. Unifying it with `{ r | field : a }` reaches the same
                // one, by way of building what is left of the record for `r`
                // — every other field of the model, for every `model.field`.
                if let Some(known) =
                    self.pool.known_row(record_var).and_then(|row| row.get(&field.value).copied())
                {
                    return Ok(known);
                }
                let field_var = self.pool.fresh_var();
                let ext = self.pool.fresh_var();
                let mut fields = std::collections::BTreeMap::new();
                fields.insert(field.value.clone(), field_var);
                let expected = self
                    .pool
                    .fresh(Content::Structure(FlatType::Record(types::Row::new(fields), ext)));
                self.unify_expr(
                    expected,
                    record_var,
                    record.region,
                    self.category_of(record),
                    Expect::Context(
                        region,
                        TContext::RecordAccess(
                            record.region,
                            record_name(record),
                            field.region,
                            field.value.to_string(),
                        ),
                    ),
                )?;
                Ok(field_var)
            }
            Update(record, fields) => {
                let record_var = self.infer_expr(record)?;
                // Likewise: when the record is known to have every field being
                // set, each new value is checked against the field directly.
                let known: Option<Vec<Variable>> = self.pool.known_row(record_var).and_then(|row| {
                    fields.iter().map(|(field, _)| row.get(&field.value).copied()).collect()
                });
                if let Some(known) = known {
                    for ((field, value), field_var) in fields.iter().zip(known) {
                        let value_var = self.infer_expr(value)?;
                        self.unify_expr(
                            field_var,
                            value_var,
                            value.region,
                            self.category_of(value),
                            Expect::Context(
                                region,
                                TContext::RecordUpdateValue(field.value.to_string()),
                            ),
                        )?;
                    }
                    return Ok(record_var);
                }
                let mut field_types = std::collections::BTreeMap::new();
                let mut value_pairs = Vec::new();
                for (field, value) in fields {
                    let field_var = self.pool.fresh_var();
                    field_types.insert(field.value.clone(), field_var);
                    value_pairs.push((field_var, value));
                }
                let ext = self.pool.fresh_var();
                let expected = self
                    .pool
                    .fresh(Content::Structure(FlatType::Record(types::Row::new(field_types), ext)));
                let record_label = record_name(record).unwrap_or_else(|| "_".to_string());
                let mentioned: Vec<(String, Region)> = fields
                    .iter()
                    .map(|(field, _)| (field.value.to_string(), field.region))
                    .collect();
                self.unify_expr(
                    expected,
                    record_var,
                    record.region,
                    self.category_of(record),
                    Expect::Context(
                        region,
                        TContext::RecordUpdateKeys(record_label, mentioned),
                    ),
                )?;
                for ((field, _), (field_var, value)) in fields.iter().zip(value_pairs) {
                    let value_var = self.infer_expr(value)?;
                    self.unify_expr(
                        field_var,
                        value_var,
                        value.region,
                        self.category_of(value),
                        Expect::Context(
                            region,
                            TContext::RecordUpdateValue(field.value.to_string()),
                        ),
                    )?;
                }
                Ok(record_var)
            }
            Record(fields) => {
                let mut field_types = std::collections::BTreeMap::new();
                for (field, value) in fields {
                    let value_var = self.infer_expr(value)?;
                    field_types.insert(field.value.clone(), value_var);
                }
                let empty = self.pool.fresh(Content::Structure(FlatType::EmptyRecord));
                Ok(self
                    .pool
                    .fresh(Content::Structure(FlatType::Record(types::Row::new(field_types), empty))))
            }
            Unit => Ok(self.pool.fresh(Content::Structure(FlatType::Unit))),
            Shader(_) => {
                // `[glsl|...|]` has type `WebGL.Shader attributes uniforms
                // varyings`. Deriving those three record types precisely would
                // require a GLSL type table plus Elm's extensible-record link
                // rules (a fragment shader may declare fewer uniforms than its
                // annotation lists). alm has no WebGL runtime, so a shader is
                // only ever pinned by its own annotation or its use site; a
                // fresh flexible type unifies with either and accepts exactly
                // the shaders Elm accepts.
                Ok(self.pool.fresh_var())
            }
            Tuple(a, b, rest) => {
                let a = self.infer_expr(a)?;
                let b = self.infer_expr(b)?;
                let c = match rest.first() {
                    Some(e) => Some(self.infer_expr(e)?),
                    None => None,
                };
                Ok(self.pool.fresh(Content::Structure(FlatType::Tuple(a, b, c))))
            }
        }
    }
}

/// Elm's rule: a type variable's name determines its constraint.
fn var_super(name: &Name) -> Option<Super> {
    let name = name.as_str();
    if name.starts_with("number") {
        Some(Super::Number)
    } else if name.starts_with("comparable") {
        Some(Super::Comparable)
    } else if name.starts_with("appendable") {
        Some(Super::Appendable)
    } else if name.starts_with("compappend") {
        Some(Super::CompAppend)
    } else {
        None
    }
}

struct GeneralizeState {
    names: FxHashMap<Variable, Name>,
    free: HashMap<Name, Variable>,
    /// Zonk memo: a pool variable resolved to a `can::Type` once, reused (as an
    /// O(1) `Rc` clone) everywhere it recurs in this scheme. The pool is a DAG —
    /// a variable can appear in many positions — but `variable_to_type` would
    /// otherwise expand it to a TREE, duplicating shared subtrees. Deeply-nested
    /// alias types (elm-athlete's style records) blow up to hundreds of
    /// thousands of nodes that way; sharing keeps the physical size at the
    /// distinct-node count. Keyed by the union-find ROOT, valid only within this
    /// state (names are per-state).
    memo: FxHashMap<Variable, can::Type>,
    counter: usize,
    /// Type-variable names that belong to an enclosing annotated definition's
    /// rigid scheme. A freshly-generated (anonymous or suggested) name must
    /// avoid these: monomorphization applies the enclosing definition's
    /// substitution (keyed by name) to inner nodes, so an inner binding whose
    /// quantified variable reused an outer rigid's name would be wrongly
    /// captured and specialized at the outer variable's concrete type. Rigid
    /// variables themselves still take their own names verbatim.
    reserved: std::collections::HashSet<Name>,
}

impl GeneralizeState {
    fn fresh_name(&mut self, _var: Variable, content: &Content) -> Name {
        match content {
            Content::RigidVar(name) => name.clone(),
            Content::RigidSuper(_, name) => name.clone(),
            Content::FlexVar(Some(name))
                if !self.reserved.contains(name)
                    && !self.names.values().any(|n| n == name) =>
            {
                name.clone()
            }
            // A super variable already named by an earlier state keeps its
            // pinned name (exactly like the FlexVar arm above): the same
            // variable re-encountered across states MUST resolve to the same
            // name, or a scheme naming it one way and a node naming it another
            // makes monomorphization's by-name substitution miss it — an
            // unsubstituted `number` silently defaults to Int while its
            // Float-pinned siblings don't (Random.Extra.frequency at Float
            // broke exactly so). Before the shared counter, this consistency
            // held by ACCIDENT: every state named its first number variable
            // plain "number", so re-encounters collided into agreement.
            Content::FlexSuper(_, Some(name))
                if !self.reserved.contains(name)
                    && !self.names.values().any(|n| n == name) =>
            {
                name.clone()
            }
            Content::FlexSuper(super_, _) => {
                // Suffix from the shared module-wide counter, so two naming
                // states can never hand out the same `numberK`/`comparableK`
                // name for distinct variables (the same cross-state collision
                // the counter prevents for letter names; monomorphization
                // substitutes by name). Downstream checks only look at the
                // prefix (`starts_with("number")`), so the suffix is free.
                let base = super_.name();
                loop {
                    let n = self.counter;
                    self.counter += 1;
                    let candidate = if n == 0 {
                        Name::from(base)
                    } else {
                        Name::from(format!("{}{}", base, n + 1))
                    };
                    if !self.names.values().any(|nm| *nm == candidate)
                        && !self.reserved.contains(&candidate)
                    {
                        return candidate;
                    }
                }
            }
            _ => {
                let mut n = self.counter;
                self.counter += 1;
                let mut name = String::new();
                loop {
                    name.insert(0, (b'a' + (n % 26) as u8) as char);
                    n /= 26;
                    if n == 0 {
                        break;
                    }
                    n -= 1;
                }
                // Avoid collisions with names already taken or reserved.
                while self.reserved.contains(&Name::from(name.as_str()))
                    || self.names.values().any(|existing| existing.as_str() == name)
                {
                    name.push('_');
                }
                Name::from(name)
            }
        }
    }
}

/// `Reporting.Error.Type.MaybeName` for the function in a call.
fn func_name(func: &can::Expr, operator_refs: &HashMap<Region, Name>) -> TMaybeName {
    use can::Expr_::*;
    match &func.value {
        // `(+) 1 2`: elm names the operator, not the function behind it.
        VarTopLevel(_) | VarForeign(..) if operator_refs.contains_key(&func.region) => {
            TMaybeName::OpName(operator_refs[&func.region].to_string())
        }
        VarLocal(name) | VarTopLevel(name) | VarForeign(_, name) => {
            TMaybeName::FuncName(name.to_string())
        }
        VarCtor(_, _, ctor) => TMaybeName::CtorName(ctor.name.to_string()),
        // A record type alias used as a constructor is canonicalized into a
        // `let` binding the alias's name (see `record_alias_ctor`). Look
        // through it, so a report names `Point` rather than "this function".
        Let(_, body) => match &body.value {
            VarLocal(name) => TMaybeName::CtorName(name.to_string()),
            _ => TMaybeName::NoName,
        },
        _ => TMaybeName::NoName,
    }
}

/// The name a record expression was written as, for "This `point` record …".
fn record_name(expr: &can::Expr) -> Option<String> {
    match &expr.value {
        can::Expr_::VarLocal(name) | can::Expr_::VarTopLevel(name) => Some(name.to_string()),
        can::Expr_::VarForeign(_, name) => Some(name.to_string()),
        _ => None,
    }
}

/// `Reporting.Error.Type.PCategory` — what kind of pattern this is.
fn pattern_category(pattern: &can::Pattern) -> TPCategory {
    use can::Pattern_::*;
    match &pattern.value {
        Record(_) => TPCategory::PRecord,
        Unit => TPCategory::PUnit,
        Tuple(..) => TPCategory::PTuple,
        List(_) | Cons(..) => TPCategory::PList,
        Ctor(_, _, ctor, _) => TPCategory::PCtor(ctor.name.to_string()),
        Int(_) => TPCategory::PInt,
        Str(_) => TPCategory::PStr,
        Chr(_) => TPCategory::PChr,
        Alias(inner, _) => pattern_category(inner),
        _ => TPCategory::PCtor(String::new()),
    }
}
