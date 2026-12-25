//! Monomorphization — phase 2.
//!
//! Starting from `main` (whose type is fully concrete), walk the call graph
//! and stamp out one specialization of every polymorphic function per
//! concrete type it is used at. This is the analysis half: it discovers the
//! set of `(function, concrete type)` instances that a typed backend must
//! emit, plus the concrete signatures at which built-in/kernel functions and
//! constructors are used (so later phases can generate typed kernels).
//!
//! It relies on the per-expression types captured by the checker
//! ([`crate::typecheck::Checked::node_types`]): at a reference to another
//! function `g`, the captured type of that reference node — expressed in the
//! *current* function's scheme variables — is substituted through the current
//! specialization to yield `g`'s concrete type here.
//!
//! This pass does both analysis and specialization across the whole project:
//! [`analyze_project`] discovers the instance set (crossing module boundaries
//! at `VarForeign` references into known modules), and [`specialize_project`]
//! builds a fully typed body for each. Only physical representation is deferred
//! — that is [`crate::ir::layout`]'s job, consulted later by the backend.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::rc::Rc;


use crate::ast::canonical as can;
use crate::data::fxhash::{FxHashMap, FxHashSet};
use crate::data::Name;
use crate::reporting::annotation::Located;
use crate::reporting::Region;

/// One concrete instance of a top-level function: the module it lives in, its
/// name, and the concrete type it is specialized at. Two uses of a polymorphic
/// function at the same concrete type share an instance.
#[derive(Debug, Clone, PartialEq)]
pub struct Instance {
    pub module: Name,
    pub name: Name,
    pub tipe: can::Type,
}

/// One module's checked data, as monomorphization consumes it.
pub struct ModuleInfo<'a> {
    pub name: Name,
    pub module: &'a can::Module,
    pub types: &'a HashMap<Name, can::Type>,
    pub node_types: &'a FxHashMap<Region, can::Type>,
}

/// A module's definitions plus the type info needed to specialize them.
struct ModuleCtx<'a> {
    defs: FxHashMap<Name, &'a can::Def>,
    types: &'a HashMap<Name, can::Type>,
    node_types: &'a FxHashMap<Region, can::Type>,
    /// True for an `effect module`: its `command`/`subscription` are synthetic
    /// top-level leaf-builders (no source def), resolved as globals.
    is_effect: bool,
    /// The module's `port` declarations. A port has no definition to specialize,
    /// so a use of one keeps its plain name for the back end to recognize.
    ports: FxHashSet<Name>,
}

/// A use of a built-in/kernel function (`VarForeign`) at a concrete type.
/// Later phases generate a typed kernel per distinct signature so unboxed
/// values need not be re-tagged at the boundary.
#[derive(Debug, Clone, PartialEq)]
pub struct ForeignUse {
    pub module: Name,
    pub name: Name,
    pub tipe: can::Type,
}

/// The result of the analysis: every reachable function specialization and
/// every concrete built-in/constructor use.
#[derive(Debug, Default)]
pub struct MonoSet {
    pub instances: Vec<Instance>,
    pub foreign_uses: Vec<ForeignUse>,
    pub error: Option<String>,
}

/// Compute the specializations reachable from `main` within a single module.
/// Convenience wrapper over [`analyze_project`].
pub fn analyze(
    module: &can::Module,
    types: &HashMap<Name, can::Type>,
    node_types: &FxHashMap<Region, can::Type>,
) -> MonoSet {
    let info = ModuleInfo {
        name: module.name.clone(),
        module,
        types,
        node_types,
    };
    analyze_project(std::slice::from_ref(&info), &module.name)
}

/// Compute the specializations reachable from the entry module's `main`
/// across the whole project. A reference to another project module's value
/// (`VarForeign` into a known module) seeds an instance in that module; a
/// reference to a built-in/kernel is recorded as a foreign use.
pub fn analyze_project(modules: &[ModuleInfo], entry: &Name) -> MonoSet {
    let ctxs = build_ctxs(modules);
    let mut set = MonoSet::default();
    // Seen instances keyed by (module, name, type).
    // Keyed by a whole type tree, probed per reference: same reasoning as the
    // set in `specialize_project`. Membership only.
    let mut seen: FxHashMap<(Name, Name, can::Type), ()> = FxHashMap::default();
    let mut queue: Vec<Instance> = Vec::new();

    if let Some(entry_ctx) = ctxs.get(entry) {
        if let Some(main_ty) = entry_ctx.types.get(&Name::from("main")) {
            enqueue(
                &mut queue,
                &mut seen,
                &mut set,
                Instance {
                    module: entry.clone(),
                    name: Name::from("main"),
                    tipe: main_ty.clone(),
                },
            );
        }
    }

    while let Some(instance) = queue.pop() {
        let Some(mctx) = ctxs.get(&instance.module) else {
            continue;
        };
        let Some(def) = mctx.defs.get(&instance.name) else {
            continue; // referenced but not defined here (e.g. a port)
        };
        let scheme = mctx
            .types
            .get(&instance.name)
            .cloned()
            .unwrap_or_else(|| instance.tipe.clone());
        let mut subst = FxHashMap::default();
        match_type(&scheme, &instance.tipe, &mut subst);

        let mut refs = Vec::new();
        collect_refs(&def.body, &mut refs);
        for node in refs {
            let Some(captured) = mctx.node_types.get(&node.region) else {
                continue;
            };
            let concrete = apply_subst(&subst, captured);
            // Seed only concrete instances. A reference whose resolved type
            // still has a free variable is either genuinely ambiguous (e.g.
            // `UL.empty : UniqueList a`, harmless — no elements) or a reference
            // inside a local `let` body whose local type variables this
            // top-level substitution cannot resolve (e.g. a helper's `a` inside
            // `listShrinkRecurse`). Seeding the latter stamps out spurious
            // free-variable specializations with a boxed (`Ref`) layout that a
            // concrete call site would later read wrongly. Specialization itself
            // (the sink fixpoint, via `spec_let`) discovers every instance that
            // is actually reached, at its true concrete type — including the
            // genuinely-ambiguous ones — so skip free-variable seeds here.
            if type_has_free_tyvar(&concrete) {
                continue;
            }
            match &node.value {
                can::Expr_::VarTopLevel(name) if mctx.defs.contains_key(name) => {
                    enqueue(
                        &mut queue,
                        &mut seen,
                        &mut set,
                        Instance {
                            module: instance.module.clone(),
                            name: name.clone(),
                            tipe: concrete,
                        },
                    );
                }
                // A reference into another project module: specialize it there.
                can::Expr_::VarForeign(module, name) if ctxs.contains_key(module) => {
                    enqueue(
                        &mut queue,
                        &mut seen,
                        &mut set,
                        Instance {
                            module: module.clone(),
                            name: name.clone(),
                            tipe: concrete,
                        },
                    );
                }
                // A built-in/kernel: recorded for typed-kernel generation.
                can::Expr_::VarForeign(module, name) => {
                    record_foreign(
                        &mut set,
                        ForeignUse {
                            module: module.clone(),
                            name: name.clone(),
                            tipe: concrete,
                        },
                    );
                }
                _ => {}
            }
        }
    }

    set
}

fn build_ctxs<'a>(modules: &'a [ModuleInfo<'a>]) -> FxHashMap<Name, ModuleCtx<'a>> {
    modules
        .iter()
        .map(|m| {
            (
                m.name.clone(),
                ModuleCtx {
                    defs: index_defs(m.module),
                    types: m.types,
                    node_types: m.node_types,
                    is_effect: m.module.manager.is_some(),
                    ports: m.module.ports.iter().map(|p| p.name.clone()).collect(),
                },
            )
        })
        .collect()
}

/// Default every unresolved `number` variable to Int, as elm does at the end
/// of inference. Instances discovered with `number`s still free (a use whose
/// context never pins them, or a node zonked in a different naming state than
/// its callee's scheme) must specialize CONCRETELY: matching an open scheme
/// against an open instance binds one variable to another under mismatched
/// numbering (`number4 -> Var(number5)`), driving a specialization whose layout
/// disagrees with its callers' (an Int-flavored record where a Float one is
/// expected — invalid IR). `mangle` and `layout_of` already Int-default these
/// names, so defaulting the instance keeps symbol, layout, and body consistent.
pub fn default_numbers(tipe: &can::Type) -> can::Type {
    // No variable at all, so no `number`: the usual case, and known without
    // looking through the type again.
    let closed = TYPE_IDS.with(|ids| {
        let mut ids = ids.borrow_mut();
        ids.active && ids.is_ground(tipe)
    });
    if closed {
        return tipe.clone();
    }
    defaulted(tipe).unwrap_or_else(|| tipe.clone())
}

/// `default_numbers`, or `None` if there is no `number` in `tipe` to default.
///
/// Whatever has none is shared with `tipe`, not copied — which is nearly
/// always all of it. A specialization's type used to be rebuilt node for node
/// here, so that no two specializations had a part in common and everything
/// that recognizes a type by where it lives (`TypeIds`) met each one new.
fn defaulted(tipe: &can::Type) -> Option<can::Type> {
    use can::Type::*;
    fn shared(new: Option<can::Type>, old: &Rc<can::Type>) -> Rc<can::Type> {
        new.map_or_else(|| old.clone(), Rc::new)
    }
    match tipe {
        Var(n) if n.as_str().starts_with("number") => {
            Some(Type(Name::from("Basics"), Name::from("Int"), Rc::new(Vec::new())))
        }
        Var(_) | Unit => None,
        Lambda(a, b) => {
            let (new_a, new_b) = (defaulted(a), defaulted(b));
            if new_a.is_none() && new_b.is_none() {
                return None;
            }
            Some(Lambda(shared(new_a, a), shared(new_b, b)))
        }
        Type(home, name, args) => {
            let new: Vec<Option<can::Type>> = args.iter().map(defaulted).collect();
            if new.iter().all(Option::is_none) {
                return None;
            }
            Some(Type(
                home.clone(),
                name.clone(),
                Rc::new(new.into_iter().zip(args.iter()).map(|(n, old)| n.unwrap_or_else(|| old.clone())).collect()),
            ))
        }
        Record(fields, ext) => {
            let new: Vec<Option<can::Type>> = fields.iter().map(|(_, t)| defaulted(t)).collect();
            if new.iter().all(Option::is_none) {
                return None;
            }
            Some(Record(
                Rc::new(
                    new.into_iter()
                        .zip(fields.iter())
                        .map(|(n, (name, old))| (name.clone(), n.unwrap_or_else(|| old.clone())))
                        .collect(),
                ),
                ext.clone(),
            ))
        }
        Tuple(a, b, c) => {
            let (new_a, new_b) = (defaulted(a), defaulted(b));
            let new_c = c.as_ref().map(|c| (defaulted(c), c));
            if new_a.is_none() && new_b.is_none() && new_c.as_ref().is_none_or(|(n, _)| n.is_none()) {
                return None;
            }
            Some(Tuple(shared(new_a, a), shared(new_b, b), new_c.map(|(n, old)| shared(n, old))))
        }
    }
}

/// Type-nesting depth beyond which the monomorphizer gives up — a runaway
/// heuristic, NOT a hard "can't compile deep types" wall. Genuine polymorphic
/// recursion (a recursive call at a strictly deeper type, legal in Elm via an
/// annotation) instantiates unboundedly many types and truly cannot be
/// monomorphized; past this depth we report a clean error instead of hanging.
/// But merely DEEP-yet-FINITE types are fine and must compile: a big record
/// decoded with a `succeed Ctor |> required f1 |> … |> required fN` pipeline
/// builds a `Decoder (a1 -> … -> aN -> Record)` whose nesting depth ≈ N, so the
/// old limit of 20 spuriously rejected records with ~20+ fields (e.g. json-schema
/// via Json.Decode.Pipeline). This bound is generous enough for realistic finite
/// types while still catching true runaway (which generates one instance per
/// depth level, so it errors after ~LIMIT instances — bounded, no hang).
/// (Layout-stationary cases like robinheghan/elm-deque never reach here: they
/// are implemented natively — see `is_native_shunted_module` in `project.rs`.)
const POLY_REC_DEPTH_LIMIT: usize = 200;

/// Node-count beyond which an instance type is treated as un-monomorphizable.
/// Distinct from the DEPTH watchdog: a type can be shallow yet enormous when
/// deeply-nested record/style aliases expand and a type variable bound to one
/// such expansion is substituted into a scheme that mentions it many times
/// (elm-athlete/athlete's `BodyBuilder.computeBlock`: a 3.8k-node scheme whose
/// `a` binds a 97k-node expanded style type, referenced ~9× → an 879k-node
/// instance that OOMs the specializer while it clones the type per body node).
/// Report a clean error instead of exhausting memory (a real risk to the host).
/// The true fix is structural type sharing (interning) so duplicated subtypes
/// don't clone; until then this bounds the damage. Tunable for investigation.
fn spec_type_node_limit() -> usize {
    // Read once: this is asked per specialization, and the environment is
    // behind a lock.
    static LIMIT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        std::env::var("ALM_SPEC_TYPE_NODE_LIMIT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(400_000)
    })
}

/// `ALM_MONO_TRACE=<name>`: the definition whose specialization to narrate.
/// Read once — it is asked at every reference in every specialized body.
fn mono_trace(name: &str) -> bool {
    static TRACED: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    TRACED.get_or_init(|| std::env::var("ALM_MONO_TRACE").ok()).as_deref() == Some(name)
}

fn speclet_trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("ALM_SPECLET_TRACE").is_ok())
}

fn poly_rec_error(module: &Name, name: &Name) -> String {
    format!(
        "`{}.{}` uses polymorphic recursion (each recursive call at a more deeply nested type), which the native backend's monomorphizer cannot yet compile.",
        module, name
    )
}

fn type_too_large_error(module: &Name, name: &Name, limit: usize) -> String {
    format!(
        "`{module}.{name}` expands to a type with over {limit} nodes, which the \
         monomorphizer cannot compile without exhausting memory.\n\n\
         This is triggered by using a function whose type involves deeply-nested \
         type aliases (records inside records — e.g. style or attribute types) at \
         a FULLY GENERIC type. The aliases are expanded at every occurrence, so a \
         type that is small when shared balloons into millions of duplicated \
         nodes. The very same function compiles fine when it is used at a \
         CONCRETE type.\n\n\
         To fix: constrain the type at the use site with a type annotation so \
         `{name}`'s type variables become concrete (e.g. annotate the value or \
         the surrounding function) instead of leaving it fully polymorphic. \
         Referencing `{module}.{name}` only as a generic value (never applied to \
         concrete arguments) is what forces the blow-up."
    )
}

/// Whether `tipe` has more than `limit` nodes counted LOGICALLY (each occurrence
/// of a shared subtree counts, no dedup). Interning shares storage, but many
/// operations — above all `mangle`, which spells the type out in full — still
/// cost O(logical size), so the logical count is the metric that actually bounds
/// compile cost. A type that is structurally small yet logically enormous
/// (deeply-nested aliases duplicated at every occurrence) still trips this and
/// is reported as an error rather than exhausting time/memory. Stops at the
/// limit, so it is O(min(logical, limit)).
fn type_exceeds_nodes(tipe: &can::Type, limit: usize) -> bool {
    fn go(t: &can::Type, n: &mut usize, limit: usize) -> bool {
        *n += 1;
        if *n > limit {
            return true;
        }
        use can::Type::*;
        match t {
            Var(_) | Unit => false,
            Lambda(a, b) => go(a, n, limit) || go(b, n, limit),
            Type(_, _, args) => args.iter().any(|a| go(a, n, limit)),
            Tuple(a, b, c) => {
                go(a, n, limit) || go(b, n, limit) || c.as_ref().map_or(false, |c| go(c, n, limit))
            }
            Record(fields, _) => fields.iter().any(|(_, t)| go(t, n, limit)),
        }
    }
    let mut n = 0;
    go(tipe, &mut n, limit)
}

fn enqueue(
    queue: &mut Vec<Instance>,
    seen: &mut FxHashMap<(Name, Name, can::Type), ()>,
    set: &mut MonoSet,
    instance: Instance,
) {
    if type_depth(&instance.tipe) > POLY_REC_DEPTH_LIMIT {
        if set.error.is_none() {
            set.error = Some(poly_rec_error(&instance.module, &instance.name));
        }
        return;
    }
    let node_limit = spec_type_node_limit();
    if type_exceeds_nodes(&instance.tipe, node_limit) {
        if set.error.is_none() {
            set.error = Some(type_too_large_error(&instance.module, &instance.name, node_limit));
        }
        return;
    }
    // Key by the type VALUE, not its Debug rendering: formatting every instance
    // type is O(size) and dominated compile time on instantiation-heavy
    // packages (elm-geometry burned minutes here).
    let key = (
        instance.module.clone(),
        instance.name.clone(),
        instance.tipe.clone(),
    );
    if seen.insert(key, ()).is_some() {
        return;
    }
    set.instances.push(instance.clone());
    queue.push(instance);
}

fn record_foreign(set: &mut MonoSet, use_: ForeignUse) {
    if !set.foreign_uses.contains(&use_) {
        set.foreign_uses.push(use_);
    }
}

/// Build a name -> definition index over top-level declarations.
fn index_defs(module: &can::Module) -> FxHashMap<Name, &can::Def> {
    let mut defs = FxHashMap::default();
    for group in &module.decls {
        match group {
            can::DeclGroup::Value(def) => {
                defs.insert(def.name.value.clone(), def);
            }
            can::DeclGroup::Recursive(group) => {
                for def in group {
                    defs.insert(def.name.value.clone(), def);
                }
            }
        }
    }
    defs
}

/// Collect every reference-like node (a var, foreign, or constructor) in an
/// expression tree. These are the call-graph edges.
fn collect_refs<'a>(expr: &'a can::Expr, out: &mut Vec<&'a can::Expr>) {
    use can::Expr_::*;
    match &expr.value {
        VarLocal(_) | VarTopLevel(_) | VarForeign(..) | VarCtor(..) => out.push(expr),
        Negate(inner) => collect_refs(inner, out),
        List(items) => items.iter().for_each(|e| collect_refs(e, out)),
        Binop(_, _, _, l, r) => {
            collect_refs(l, out);
            collect_refs(r, out)
        }
        Lambda(_, body) => collect_refs(body, out),
        Call(f, args) => {
            collect_refs(f, out);
            args.iter().for_each(|e| collect_refs(e, out))
        }
        If(branches, otherwise) => {
            for (c, b) in branches {
                collect_refs(c, out);
                collect_refs(b, out)
            }
            collect_refs(otherwise, out)
        }
        Let(decls, body) => {
            for decl in decls {
                match decl {
                    can::LetDecl::Def(def) => collect_refs(&def.body, out),
                    can::LetDecl::Recursive(defs) => {
                        defs.iter().for_each(|d| collect_refs(&d.body, out))
                    }
                    can::LetDecl::Destruct(_, value) => collect_refs(value, out),
                }
            }
            collect_refs(body, out)
        }
        Case(scrutinee, branches) => {
            collect_refs(scrutinee, out);
            branches.iter().for_each(|(_, b)| collect_refs(b, out))
        }
        Access(record, _) => collect_refs(record, out),
        Update(record, fields) => {
            collect_refs(record, out);
            fields.iter().for_each(|(_, v)| collect_refs(v, out))
        }
        Record(fields) => fields.iter().for_each(|(_, v)| collect_refs(v, out)),
        Tuple(a, b, rest) => {
            collect_refs(a, out);
            collect_refs(b, out);
            rest.iter().for_each(|e| collect_refs(e, out))
        }
        Chr(_) | Str(_) | Int(_) | Float(_) | Accessor(_) | Unit | Shader(_) => {}
    }
}

/// One-directional match: `generic` carries the type variables, `concrete`
/// is (ideally) ground. Bind each variable to the concrete type facing it.
/// Structural mismatches are tolerated — an unbound variable simply stays
/// unbound, which is fine for phantom variables.
fn match_type(generic: &can::Type, concrete: &can::Type, subst: &mut FxHashMap<Name, can::Type>) {
    use can::Type::*;
    match (generic, concrete) {
        (Var(name), _) => {
            subst.entry(name.clone()).or_insert_with(|| concrete.clone());
        }
        (Lambda(a1, b1), Lambda(a2, b2)) => {
            match_type(a1, a2, subst);
            match_type(b1, b2, subst);
        }
        (Type(_, _, args1), Type(_, _, args2)) if args1.len() == args2.len() => {
            for (a, b) in args1.iter().zip(args2.iter()) {
                match_type(a, b, subst);
            }
        }
        (Tuple(a1, b1, c1), Tuple(a2, b2, c2)) => {
            match_type(a1, a2, subst);
            match_type(b1, b2, subst);
            if let (Some(c1), Some(c2)) = (c1, c2) {
                match_type(c1, c2, subst);
            }
        }
        (Record(f1, ext1), Record(f2, _)) => {
            for (at, (name, t1)) in f1.iter().enumerate() {
                // In the same place in both, nearly always.
                let facing = match f2.get(at) {
                    Some((n, t2)) if n == name => Some(t2),
                    _ => f2.iter().find(|(n, _)| n == name).map(|(_, t2)| t2),
                };
                if let Some(t2) = facing {
                    match_type(t1, t2, subst);
                }
            }
            // A row variable (`{ r | field : t }`) stands for the concrete
            // record's fields not named explicitly here. Bind it so the open
            // record specializes to the full closed record — otherwise the
            // typed backend would lay it out with only the mentioned fields and
            // read subsequent fields at the wrong struct offsets.
            if let Some(ext) = ext1 {
                let named: FxHashSet<&Name> =
                    f1.iter().map(|(n, _)| n).collect();
                let extra: Vec<(Name, can::Type)> = f2
                    .iter()
                    .filter(|(n, _)| !named.contains(n))
                    .cloned()
                    .collect();
                subst
                    .entry(ext.clone())
                    .or_insert_with(|| Record(Rc::new(extra), None));
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Specialized bodies
//
// Having discovered the instance set, `specialize_program` rebuilds each
// instance's body as a *typed* tree: every node carries its concrete type
// (the checker-captured type run through the instance's substitution) and
// every reference to another top-level function is resolved to that callee's
// mangled specialization name. This is the codegen-ready form; layouts and
// typed codegen consume it.
// ---------------------------------------------------------------------------

/// A fully monomorphized program: one typed function per specialization.
#[derive(Debug)]
pub struct MonoProgram {
    pub functions: Vec<TypedFn>,
    /// A fatal specialization diagnosis (e.g. polymorphic recursion driving
    /// unbounded instantiation) — reported instead of hanging or blowing the
    /// compiler's stack.
    pub error: Option<String>,
    /// Effect managers to register at program start (empty unless the project
    /// has `effect module`s). Each names the mangled runtime entry points
    /// (instantiated at the app's concrete message type) the WasmGC runtime
    /// wires into a manager process.
    pub managers: Vec<ManagerReg>,
}

/// One effect manager, ready for the backend to register. `index` is the
/// small integer the `command`/`subscription` leaves carry (assigned in
/// project order); the `*_mangled` names are the specialized entry points.
#[derive(Debug, Clone)]
pub struct ManagerReg {
    pub home: Name,
    pub index: u32,
    pub init: Name,
    pub on_effects: Name,
    pub on_self_msg: Name,
    pub cmd_map: Option<Name>,
    pub sub_map: Option<Name>,
}

/// A specialized function: its mangled name, the source name and concrete
/// type it came from, its typed parameters, and its typed body. `module` and
/// `region` locate the definition in its source `.elm` module for debug info.
#[derive(Debug, Clone)]
pub struct TypedFn {
    pub mangled: Name,
    pub original: Name,
    pub module: Name,
    pub tipe: can::Type,
    pub params: Vec<(can::Pattern, can::Type)>,
    pub body: TypedExpr,
    /// Source region of the definition (used for DWARF line info).
    pub region: Region,
}

/// An expression annotated with its concrete type and source region.
#[derive(Debug, Clone)]
pub struct TypedExpr {
    pub tipe: can::Type,
    pub kind: TypedKind,
    /// Source region this expression was built from. Synthetic (desugared)
    /// nodes inherit their enclosing expression's region.
    pub region: Region,
}

#[derive(Debug, Clone)]
pub enum TypedKind {
    Int(i64),
    Float(f64),
    Str(String),
    Chr(char),
    Unit,
    /// A locally-bound variable (lambda/let/case/argument).
    Local(Name),
    /// A resolved reference to another specialization (mangled name).
    Global(Name),
    /// A built-in/kernel value. The typed backend compiles known ones to
    /// specialized inline code (`gen_kernel`) and falls back to the uniform
    /// runtime closure for the rest.
    Foreign(Name, Name),
    Ctor(Name, Name, can::Ctor),
    List(Vec<TypedExpr>),
    Negate(Box<TypedExpr>),
    Binop(Name, Name, Name, Box<TypedExpr>, Box<TypedExpr>),
    Lambda(Vec<(can::Pattern, can::Type)>, Box<TypedExpr>),
    Call(Box<TypedExpr>, Vec<TypedExpr>),
    If(Vec<(TypedExpr, TypedExpr)>, Box<TypedExpr>),
    Let(Vec<TypedLetDecl>, Box<TypedExpr>),
    Case(Box<TypedExpr>, Vec<(can::Pattern, TypedExpr)>),
    Accessor(Name),
    Access(Box<TypedExpr>, Name),
    Update(Box<TypedExpr>, Vec<(Name, TypedExpr)>),
    Record(Vec<(Name, TypedExpr)>),
    Tuple(Box<TypedExpr>, Box<TypedExpr>, Option<Box<TypedExpr>>),
}

#[derive(Debug, Clone)]
pub enum TypedLetDecl {
    /// A local definition, specialized with the enclosing substitution.
    /// (Polymorphic-in-context local helpers are not yet split per type.)
    Def {
        name: Name,
        params: Vec<(can::Pattern, can::Type)>,
        body: TypedExpr,
    },
    Recursive(Vec<TypedLetDecl>),
    Destruct(can::Pattern, TypedExpr),
}

/// Analyze, then build a typed body for every discovered instance.
/// Analyze and specialize a single module. Convenience wrapper over
/// [`specialize_project`].
pub fn specialize_program(
    module: &can::Module,
    types: &HashMap<Name, can::Type>,
    node_types: &FxHashMap<Region, can::Type>,
) -> MonoProgram {
    let info = ModuleInfo {
        name: module.name.clone(),
        module,
        types,
        node_types,
    };
    specialize_project(std::slice::from_ref(&info), &module.name)
}

/// Analyze and specialize a whole project, emitting one typed function per
/// reachable specialization across all modules.
pub fn specialize_project(modules: &[ModuleInfo], entry: &Name) -> MonoProgram {
    // What has to be compiled once for each type it is used at (see `Share`)
    // is found by compiling it: a round that meets such a function starts
    // again knowing it. A program that never asks `Debug.toString` for a
    // value of a type it does not know goes round once.
    let mut apart: FxHashSet<(Name, Name)> = FxHashSet::default();
    let mut on = share_enabled();
    for round in 0.. {
        // More rounds than there could be reasons for: every instance for
        // itself, which is always right.
        if round == 8 {
            on = false;
        }
        match specialize_once(modules, entry, on, &apart) {
            Ok(program) => {
                if std::env::var_os("ALM_SHARE_DEBUG").is_some() {
                    eprintln!("shared instances: {} round(s), {} functions", round + 1, program.functions.len());
                    let mut names: Vec<String> = apart.iter().map(|(module, name)| format!("{module}.{name}")).collect();
                    names.sort();
                    for name in names {
                        eprintln!("  apart: {name}");
                    }
                }
                return program;
            }
            Err(more) => apart.extend(more),
        }
    }
    unreachable!()
}

/// `specialize_project` with the functions in `apart` compiled for each type
/// they are used at. `Err` is the functions that turned out to need that too,
/// none of them in `apart`: what was compiled is then of no use.
fn specialize_once(
    modules: &[ModuleInfo],
    entry: &Name,
    sharing: bool,
    apart: &FxHashSet<(Name, Name)>,
) -> Result<MonoProgram, FxHashSet<(Name, Name)>> {
    let _type_ids = FreshTypeIds::new();
    let ctxs = build_ctxs(modules);
    let share = Share::new(sharing, apart);

    let mut functions: Vec<TypedFn> = Vec::new();
    // The functions whose type has more arrows than they have parameters:
    // where each is in `functions`, and the type of its body.
    let mut short: Vec<(usize, can::Type)> = Vec::new();
    // A worklist fixpoint seeded from `main`: specializing a body resolves every
    // project reference in it to a concrete `Global` and pushes that onto
    // `sink`, so the closure of references *is* the reachable set. Distinct
    // instances that share a mangled name (several `number` variables → `Int`,
    // or layout-identical `Ref` specializations) are compiled once.
    //
    // `analyze_project` used to seed this with its own full traversal, and the
    // fixpoint then discovered the rest. On a real application that pass cost
    // 312 ms of a 970 ms monomorphization and added nothing: the set of emitted
    // functions is identical with and without it (9,861 either way on
    // exosphere), because anything it finds is reachable from `main` and the
    // fixpoint walks the same references. The runaway-specialization watchdog is
    // not lost with it — the worklist loop below carries its own. `ALM_MONO_ANALYZE=1`
    // restores the old seeding, to bisect against if a specialization ever does
    // go missing.
    let sink: std::cell::RefCell<Vec<Instance>> = std::cell::RefCell::new(Vec::new());
    // FxHash, not SipHash: these keys are long mangled names and this set is
    // probed once per discovered reference, which put SipHash at 14% of a real
    // application's build. Membership only — never iterated, so the hasher
    // cannot reach the output (see `data::fxhash`).
    //
    // Shared with the specializer, which asks at each reference whether the
    // instance it names is new: only a new one is put on `sink`.
    let seen: std::cell::RefCell<FxHashSet<Name>> = Default::default();
    let mut worklist: Vec<Instance> = Vec::new();
    let mut error: Option<String> = None;
    let seed = |inst: Instance, worklist: &mut Vec<Instance>| {
        if seen.borrow_mut().insert(mangle(&inst.module, &inst.name, &inst.tipe)) {
            worklist.push(inst);
        }
    };
    if std::env::var_os("ALM_MONO_ANALYZE").is_some() {
        let analyzed = analyze_project(modules, entry);
        error = analyzed.error.clone();
        for inst in analyzed.instances {
            seed(inst, &mut worklist);
        }
    } else if let Some(main_ty) = ctxs.get(entry).and_then(|c| c.types.get(&Name::from("main"))) {
        seed(
            Instance {
                module: entry.clone(),
                name: Name::from("main"),
                tipe: default_numbers(main_ty),
            },
            &mut worklist,
        );
    }

    // Effect managers: the runtime — not `main` — calls init/onEffects/
    // onSelfMsg/cmdMap/subMap, so they're unreachable from the normal analysis.
    // Seed them at the app's concrete message type (`msg`), taking state/selfMsg/
    // err from the pinned entry-point types (typecheck::constrain_effect_manager).
    // `command`/`subscription` are synthesized on demand below.
    let app_msg = app_msg_type(&ctxs, entry);
    let mut managers: Vec<ManagerReg> = Vec::new();
    let mut mgr_by_home: FxHashMap<Name, u32> = FxHashMap::default();
    for m in modules {
        let Some(manager) = &m.module.manager else {
            continue;
        };
        let home = m.module.name.clone();
        let index = managers.len() as u32;
        mgr_by_home.insert(home.clone(), index);
        // Instantiate an entry point at its pinned type with `msg` etc. → app msg.
        let mut concrete = |name: &str| -> Option<Name> {
            let pinned = ctxs.get(&home)?.types.get(&Name::from(name))?;
            let tipe = default_numbers(&subst_free_vars(pinned, &app_msg));
            let inst = Instance { module: home.clone(), name: Name::from(name), tipe: tipe.clone() };
            let mangled = mangle(&inst.module, &inst.name, &inst.tipe);
            if seen.borrow_mut().insert(mangled.clone()) {
                worklist.push(inst);
            }
            Some(mangled)
        };
        let (has_cmd, has_sub) = match manager {
            can::Manager::Cmd(_) => (true, false),
            can::Manager::Sub(_) => (false, true),
            can::Manager::Fx(_, _) => (true, true),
        };
        let reg = ManagerReg {
            home: home.clone(),
            index,
            init: concrete("init").unwrap_or_else(|| Name::from("")),
            on_effects: concrete("onEffects").unwrap_or_else(|| Name::from("")),
            on_self_msg: concrete("onSelfMsg").unwrap_or_else(|| Name::from("")),
            cmd_map: has_cmd.then(|| concrete("cmdMap")).flatten(),
            sub_map: has_sub.then(|| concrete("subMap")).flatten(),
        };
        managers.push(reg);
    }

    let mut wi = 0;
    while wi < worklist.len() && error.is_none() {
        let mut instance = worklist[wi].clone();
        // Watchdog: specialization discovers further instances (via `sink`), so
        // a polymorphic recursion can still surface here even when the analysis
        // seed was shallow. See `POLY_REC_DEPTH_LIMIT`.
        //
        // Both this and the next are properties of the type, known since it
        // was first given an id; only a type with a free variable in it, which
        // has none, is walked.
        let measured = TYPE_IDS.with(|ids| ids.borrow_mut().measure(&instance.tipe));
        let depth = measured.map_or_else(|| type_depth(&instance.tipe), |(depth, _)| depth);
        if depth > POLY_REC_DEPTH_LIMIT {
            error = Some(poly_rec_error(&instance.module, &instance.name));
            break;
        }
        // Node-count watchdog (bloated-alias types, see `spec_type_node_limit`):
        // caught here before `spec.expr` clones the type across every body node.
        let node_limit = spec_type_node_limit();
        let too_large = match measured {
            Some((_, size)) => size > node_limit as u64,
            None => type_exceeds_nodes(&instance.tipe, node_limit),
        };
        if too_large {
            error = Some(type_too_large_error(&instance.module, &instance.name, node_limit));
            break;
        }
        // Specialize at the number-defaulted type (see `default_numbers`); the
        // reference sites' mangled names already Int-default, so the symbol,
        // the layout, and the copy compiled here all agree.
        instance.tipe = default_numbers(&instance.tipe);
        wi += 1;
        let Some(mctx) = ctxs.get(&instance.module) else {
            continue;
        };
        let Some(def) = mctx.defs.get(&instance.name) else {
            // Effect module: `command`/`subscription` have no source definition;
            // synthesize a leaf-builder tagged with the module's manager index.
            let nm = instance.name.as_str();
            if (nm == "command" || nm == "subscription") {
                if let Some(&idx) = mgr_by_home.get(&instance.module) {
                    if let Some(f) = synth_leaf_fn(&instance, idx) {
                        functions.push(f);
                    }
                }
            }
            continue;
        };
        let mangled = mangle(&instance.module, &instance.name, &instance.tipe);
        if mono_trace(instance.name.as_str()) {
            eprintln!(
                "[mono spec {}] inst={:?}\n   scheme={:?}",
                instance.name.as_str(),
                instance.tipe,
                mctx.types.get(&instance.name)
            );
        }
        let scheme = mctx
            .types
            .get(&instance.name)
            .cloned()
            .unwrap_or_else(|| instance.tipe.clone());
        let mut subst = FxHashMap::default();
        // Nothing to find in a type with no variable, which is what most of
        // an application's own functions have, over its largest records.
        if !is_ground(&scheme) {
            match_type(&scheme, &instance.tipe, &mut subst);
        }

        // Peel argument types off the concrete function type.
        let mut params = Vec::new();
        let mut remaining = instance.tipe.clone();
        for arg in &def.args {
            match remaining {
                can::Type::Lambda(a, b) => {
                    params.push((arg.clone(), (*a).clone()));
                    remaining = (*b).clone();
                }
                other => {
                    params.push((arg.clone(), other.clone()));
                    remaining = other;
                }
            }
        }

        let spec = Specializer {
            module: &instance.module,
            owner: &instance.name,
            ctx: mctx,
            project: &ctxs,
            sink: &sink,
            seen: &seen,
            share: &share,
        };
        let mut body = spec.expr(&def.body, &subst);
        // `f a = \b -> e` is the function of two it says.
        while let TypedKind::Lambda(more, inner) = body.kind {
            for _ in &more {
                if let can::Type::Lambda(_, b) = remaining {
                    remaining = (*b).clone();
                }
            }
            params.extend(more);
            body = *inner;
        }
        // Where the type has more arrows than there are parameters, the body
        // is itself a function: `held = mk 20000`, `mk a = let t = … in \b -> …`.
        // Whether it gets a parameter for each of those arrows is decided
        // below, when every function is there to be asked about.
        if matches!(remaining, can::Type::Lambda(..)) {
            body.tipe = remaining.clone();
            short.push((functions.len(), remaining));
        }
        functions.push(TypedFn {
            mangled,
            original: instance.name.clone(),
            module: instance.module.clone(),
            tipe: instance.tipe.clone(),
            params,
            body,
            region: def.name.region,
        });
        // Enqueue every new instance this body's references demanded.
        worklist.append(&mut sink.borrow_mut());
    }
    if error.is_none() {
        if let Some(more) = share.settle() {
            return Err(more);
        }
    }

    // A function whose body is a function gets a parameter for each arrow of
    // that too (`foo = List.map f` is compiled as `foo xs = List.map f xs`:
    // called by name, nothing made to be called), but only where the body
    // costs nothing to work out again (`inert`). `mk a = let t = work a in
    // \b -> t + b` stays a function of one that returns a function: with two
    // parameters, `mk 20000` did `work 20000` at every call of what it gave
    // back, where JavaScript and native code do it once. Whether a body is
    // inert depends on how many parameters the functions it names get, so
    // this goes round until nothing changes; what refers to itself through
    // such a body is left as it is written.
    //
    // The functions the runtime calls of an effect manager are called with
    // the arguments their types say, so they get them all.
    let forced: FxHashSet<&Name> = managers
        .iter()
        .flat_map(|m| [Some(&m.init), Some(&m.on_effects), Some(&m.on_self_msg), m.cmd_map.as_ref(), m.sub_map.as_ref()])
        .flatten()
        .collect();
    let mut arity: FxHashMap<Name, usize> =
        functions.iter().map(|f| (f.mangled.clone(), f.params.len())).collect();
    let mut open: Vec<usize> = (0..short.len()).collect();
    loop {
        let before = open.len();
        open.retain(|&at| {
            let (index, rest) = &short[at];
            let f = &functions[*index];
            if forced.contains(&f.mangled) || !written_arity() || inert(&f.body, &arity) {
                arity.insert(f.mangled.clone(), f.params.len() + arrows(rest));
                false
            } else {
                true
            }
        });
        if open.len() == before {
            break;
        }
    }
    // `ALM_ARITY_DEBUG=1` names the functions left with the parameters they
    // are written with, and how many arrows their bodies keep.
    if std::env::var_os("ALM_ARITY_DEBUG").is_some() {
        for &at in &open {
            let (index, rest) = &short[at];
            let f = &functions[*index];
            eprintln!("written arity: {}.{} takes {}, returns a function of {}", f.module, f.original, f.params.len(), arrows(rest));
        }
    }
    let mut short: FxHashMap<usize, can::Type> = short.into_iter().collect();
    for (index, f) in functions.iter_mut().enumerate() {
        let mut reducer = Reducer { inlinable: FxHashMap::default(), fresh: 0, arity: &arity };
        let hole = TypedExpr { tipe: can::Type::Unit, kind: TypedKind::Unit, region: f.region };
        let mut body = reducer.opt(std::mem::replace(&mut f.body, hole));
        if let Some(rest) = short.remove(&index) {
            if arity[&f.mangled] > f.params.len() {
                body.tipe = rest;
                body = reducer.spread(&mut f.params, body, "_etf_", f.region);
            }
        }
        f.body = body;
    }

    // `ALM_MONO_DUMP=<file>` writes the sorted mangled names of every emitted
    // specialization. Comparing two builds' dumps answers "did that change what
    // gets compiled?" — which byte-comparing the output cannot, since it also
    // moves with emission order.
    if let Some(path) = std::env::var_os("ALM_MONO_DUMP") {
        let mut names: Vec<&str> = functions.iter().map(|f| f.mangled.as_str()).collect();
        names.sort();
        std::fs::write(path, names.join("\n")).unwrap();
    }
    Ok(MonoProgram { functions, error, managers })
}

/// The app's concrete message type, from the entry module's
/// `main : Program flags model msg` (the 3rd type argument). Effect managers
/// instantiate their runtime entry points at this `msg`. Falls back to Unit.
fn app_msg_type(ctxs: &FxHashMap<Name, ModuleCtx>, entry: &Name) -> can::Type {
    ctxs.get(entry)
        .and_then(|c| c.types.get(&Name::from("main")))
        .and_then(|t| match t {
            can::Type::Type(_, n, args) if n.as_str() == "Program" && args.len() == 3 => {
                Some(args[2].clone())
            }
            _ => None,
        })
        .unwrap_or(can::Type::Unit)
}

/// Replace every non-numeric free type variable with `target`. Numeric vars
/// (`number*`/`comparable*`/`appendable*`) are left for `default_numbers`.
/// Used to instantiate manager entry points: `msg`/`selfMsg`/`err` become the
/// app msg (the runtime threads these as boxed values); a numeric `state`
/// defaults to Int; a concrete `state` was already substitution-free.
fn subst_free_vars(tipe: &can::Type, target: &can::Type) -> can::Type {
    use can::Type::*;
    match tipe {
        Var(n)
            if n.as_str().starts_with("number")
                || n.as_str().starts_with("comparable")
                || n.as_str().starts_with("appendable") =>
        {
            tipe.clone()
        }
        Var(_) => target.clone(),
        Unit => Unit,
        Lambda(a, b) => Lambda(
            Rc::new(subst_free_vars(a, target)),
            Rc::new(subst_free_vars(b, target)),
        ),
        Type(h, n, args) => Type(
            h.clone(),
            n.clone(),
            Rc::new(args.iter().map(|a| subst_free_vars(a, target)).collect()),
        ),
        Record(fields, ext) => Record(
            Rc::new(
                fields
                    .iter()
                    .map(|(k, v)| (k.clone(), subst_free_vars(v, target)))
                    .collect(),
            ),
            ext.clone(),
        ),
        Tuple(a, b, c) => Tuple(
            Rc::new(subst_free_vars(a, target)),
            Rc::new(subst_free_vars(b, target)),
            c.as_ref().map(|c| Rc::new(subst_free_vars(c, target))),
        ),
    }
}

/// Synthesize `command`/`subscription value = Elm.Kernel.Platform.leaf idx
/// value` for an effect module (they have no source definition). `instance.tipe`
/// is the concrete `LeafType msg -> Cmd/Sub msg`.
fn synth_leaf_fn(instance: &Instance, idx: u32) -> Option<TypedFn> {
    let (arg_ty, res_ty) = match &instance.tipe {
        can::Type::Lambda(a, b) => ((**a).clone(), (**b).clone()),
        _ => return None,
    };
    let region = Region::ZERO;
    let int_ty = can::Type::Type(Name::from("Basics"), Name::from("Int"), Rc::new(Vec::new()));
    let vname = Name::from("v");
    let leaf = TypedExpr {
        tipe: res_ty.clone(),
        region,
        kind: TypedKind::Foreign(Name::from("Elm.Kernel.Platform"), Name::from("leaf")),
    };
    let body = TypedExpr {
        tipe: res_ty,
        region,
        kind: TypedKind::Call(
            Box::new(leaf),
            vec![
                TypedExpr { tipe: int_ty, region, kind: TypedKind::Int(idx as i64) },
                TypedExpr { tipe: arg_ty.clone(), region, kind: TypedKind::Local(vname.clone()) },
            ],
        ),
    };
    Some(TypedFn {
        mangled: mangle(&instance.module, &instance.name, &instance.tipe),
        original: instance.name.clone(),
        module: instance.module.clone(),
        tipe: instance.tipe.clone(),
        params: vec![(Located::new(region, can::Pattern_::Var(vname)), arg_ty)],
        body,
        region,
    })
}

/// Beta-reduces statically-known applications so higher-order glue over
/// non-word values (records/tuples) compiles to direct calls instead of
/// building and applying a boxed closure. A closure's uniform calling
/// convention passes every argument as one machine word, so a multi-word value
/// (a record like elm-flate's `BitWriter`, a tuple) is heap-boxed on the way in
/// and unboxed on the way out — per application, which is catastrophic in a hot
/// loop (`Symbol.encode` threads a `BitWriter` through `maybeExtra`/
/// `maybeDistance` per compressed symbol).
///
/// The reductions, all effect-preserving (Elm is pure):
///   - `x |> f` / `f <| x`      -> apply `f` to `x`
///   - `identity x`             -> `x`
///   - `always x _`             -> `x`
///   - `(f >> g) x`             -> `g (f x)`;  `(f << g) x` -> `f (g x)`
///   - `(f a…) b…`              -> `f a… b…`   (currying is associative)
///   - `(case s of … -> fᵢ) x` -> `case s of … -> fᵢ x` (args hoisted so the
///                                 scrutinee and each argument evaluate once)
///   - a zero-parameter function-typed `let` binding is inlined at application
///     sites, so the cases above fire on it (its now-dead binding is DCE'd).
/// Anything not matched stays an ordinary `Call`, which the backend compiles as
/// before. Lambdas are left as calls — the backend already inlines a saturated
/// lambda application without boxing.
struct Reducer<'a> {
    /// Zero-parameter, function-typed local bindings, inlined where applied.
    inlinable: FxHashMap<Name, TypedExpr>,
    fresh: usize,
    /// How many parameters each function of the program is compiled with.
    arity: &'a FxHashMap<Name, usize>,
}

impl Reducer<'_> {
    /// Give a function whose body is a function a parameter for each arrow of
    /// that too, and the body those: `\x -> g x`, of a `g` of two, is
    /// `\x y -> g x y`. Only where the body is `inert`; see where
    /// `specialize_project` does this for the functions of the program.
    fn cover(
        &mut self,
        params: &mut Vec<(can::Pattern, can::Type)>,
        body: TypedExpr,
        prefix: &str,
        region: Region,
    ) -> TypedExpr {
        if !matches!(body.tipe, can::Type::Lambda(..)) || (written_arity() && !inert(&body, self.arity)) {
            return body;
        }
        self.spread(params, body, prefix, region)
    }

    /// `cover`, unasked.
    fn spread(
        &mut self,
        params: &mut Vec<(can::Pattern, can::Type)>,
        body: TypedExpr,
        prefix: &str,
        region: Region,
    ) -> TypedExpr {
        let mut rest = body.tipe.clone();
        let mut args = Vec::new();
        while let can::Type::Lambda(a, b) = rest {
            let name = Name::from(format!("{prefix}{}_{}_{}", region.start.row, region.start.col, args.len()));
            params.push((Located::new(region, can::Pattern_::Var(name.clone())), (*a).clone()));
            args.push(TypedExpr { tipe: (*a).clone(), kind: TypedKind::Local(name), region });
            rest = (*b).clone();
        }
        self.apply(body, args, rest, region)
    }

    fn opt(&mut self, e: TypedExpr) -> TypedExpr {
        let kind = match e.kind {
            // `l |> r` is `r l`; `l <| r` is `l r`.
            TypedKind::Binop(ref op, ..) if op.as_str() == "|>" || op.as_str() == "<|" => {
                let (op, _h, _f, l, r) = match e.kind {
                    TypedKind::Binop(op, h, f, l, r) => (op, h, f, l, r),
                    _ => unreachable!(),
                };
                let (l, r) = (self.opt(*l), self.opt(*r));
                let (func, arg) = if op.as_str() == "|>" { (r, l) } else { (l, r) };
                return self.apply(func, vec![arg], e.tipe, e.region);
            }
            TypedKind::Call(f, args) => {
                let f = self.opt(*f);
                let args = args.into_iter().map(|a| self.opt(a)).collect();
                return self.apply(f, args, e.tipe, e.region);
            }
            TypedKind::Let(decls, body) => {
                // Optimize each declaration; record zero-param function-typed
                // Defs as inlinable for this let's scope, then restore.
                let mut added = Vec::new();
                let decls: Vec<TypedLetDecl> = decls
                    .into_iter()
                    .map(|d| self.opt_decl(d, &mut added))
                    .collect();
                let body = self.opt(*body);
                for n in added {
                    self.inlinable.remove(&n);
                }
                TypedKind::Let(decls, Box::new(body))
            }
            TypedKind::Case(scrut, branches) => TypedKind::Case(
                Box::new(self.opt(*scrut)),
                branches.into_iter().map(|(p, b)| (p, self.opt(b))).collect(),
            ),
            TypedKind::If(branches, otherwise) => TypedKind::If(
                branches
                    .into_iter()
                    .map(|(c, b)| (self.opt(c), self.opt(b)))
                    .collect(),
                Box::new(self.opt(*otherwise)),
            ),
            TypedKind::Lambda(mut ps, b) => {
                let b = self.opt(*b);
                let b = self.cover(&mut ps, b, "_eta", e.region);
                TypedKind::Lambda(ps, Box::new(b))
            }
            TypedKind::List(xs) => TypedKind::List(xs.into_iter().map(|x| self.opt(x)).collect()),
            TypedKind::Negate(x) => TypedKind::Negate(Box::new(self.opt(*x))),
            TypedKind::Binop(op, h, f, l, r) => {
                TypedKind::Binop(op, h, f, Box::new(self.opt(*l)), Box::new(self.opt(*r)))
            }
            TypedKind::Access(r, n) => TypedKind::Access(Box::new(self.opt(*r)), n),
            TypedKind::Update(r, fs) => TypedKind::Update(
                Box::new(self.opt(*r)),
                fs.into_iter().map(|(n, v)| (n, self.opt(v))).collect(),
            ),
            TypedKind::Record(fs) => {
                TypedKind::Record(fs.into_iter().map(|(n, v)| (n, self.opt(v))).collect())
            }
            TypedKind::Tuple(a, b, c) => TypedKind::Tuple(
                Box::new(self.opt(*a)),
                Box::new(self.opt(*b)),
                c.map(|c| Box::new(self.opt(*c))),
            ),
            other => other,
        };
        TypedExpr { tipe: e.tipe, kind, region: e.region }
    }

    fn opt_decl(&mut self, d: TypedLetDecl, added: &mut Vec<Name>) -> TypedLetDecl {
        match d {
            TypedLetDecl::Def { name, mut params, body } => {
                let mut body = self.opt(body);
                // A `let f = <function-valued expr>` (no parameters of its own):
                // inline it at its application sites so pipes/compositions/cases
                // in its body reduce there.
                // Only what costs nothing to work out again: `adder (sum xs)`
                // written at each call of it is `sum xs` at each call.
                if params.is_empty() {
                    if matches!(body.tipe, can::Type::Lambda(..)) && repeats_free(&body, self.arity) {
                        self.inlinable.insert(name.clone(), body.clone());
                        added.push(name.clone());
                    }
                } else {
                    let region = body.region;
                    body = self.cover(&mut params, body, "_etl_", region);
                }
                TypedLetDecl::Def { name, params, body }
            }
            TypedLetDecl::Recursive(defs) => TypedLetDecl::Recursive(
                defs.into_iter().map(|d| self.opt_decl(d, added)).collect(),
            ),
            TypedLetDecl::Destruct(p, v) => TypedLetDecl::Destruct(p, self.opt(v)),
        }
    }

    /// Apply `func` to `args`, reducing structurally where possible. `tipe` is
    /// the type of the whole application (used only as a fallback).
    fn apply(
        &mut self,
        func: TypedExpr,
        mut args: Vec<TypedExpr>,
        tipe: can::Type,
        region: Region,
    ) -> TypedExpr {
        if args.is_empty() {
            return func;
        }
        let result_ty = peel_arrows_ty(&func.tipe, args.len()).unwrap_or_else(|| tipe.clone());
        match func.kind {
            // Currying is associative: `(f a…) b…` == `f a… b…`.
            TypedKind::Call(f, mut a1) => {
                a1.append(&mut args);
                self.apply(*f, a1, tipe, region)
            }
            TypedKind::Foreign(ref m, ref n)
                if m.as_str() == "Basics" && n.as_str() == "identity" && args.len() == 1 =>
            {
                args.pop().unwrap()
            }
            TypedKind::Foreign(ref m, ref n)
                if m.as_str() == "Basics" && n.as_str() == "always" && args.len() >= 2 =>
            {
                let x = args.remove(0);
                args.remove(0); // the ignored argument
                self.apply(x, args, tipe, region)
            }
            // `(f >> g) x` = `g (f x)`; `(f << g) x` = `f (g x)`.
            TypedKind::Binop(ref op, .., ref f, ref g)
                if (op.as_str() == ">>" || op.as_str() == "<<") && args.len() == 1 =>
            {
                let compose_r = op.as_str() == ">>";
                let (f, g) = (f.as_ref().clone(), g.as_ref().clone());
                let (first, second) = if compose_r { (f, g) } else { (g, f) };
                let fx = self.apply(first, args, tipe.clone(), region);
                self.apply(second, vec![fx], tipe, region)
            }
            // Nested pipes appearing directly in function position.
            TypedKind::Binop(ref op, .., ref l, ref r)
                if op.as_str() == "|>" || op.as_str() == "<|" =>
            {
                let pipe_r = op.as_str() == "|>";
                let (l, r) = (l.as_ref().clone(), r.as_ref().clone());
                let (func2, arg2) = if pipe_r { (r, l) } else { (l, r) };
                let inner = self.apply(func2, vec![arg2], func.tipe.clone(), region);
                self.apply(inner, args, tipe, region)
            }
            TypedKind::Local(ref name) if self.inlinable.contains_key(name) => {
                let body = self.inlinable[name].clone();
                self.apply(body, args, tipe, region)
            }
            // Push the application into every branch, hoisting the arguments (and
            // scrutinee/condition, already evaluated) so they run once.
            TypedKind::Case(scrut, branches) => {
                let (bindings, args) = self.hoist(args);
                let branches = branches
                    .into_iter()
                    .map(|(p, b)| (p, self.apply(b, args.clone(), result_ty.clone(), region)))
                    .collect();
                let case = TypedExpr {
                    tipe: result_ty,
                    kind: TypedKind::Case(scrut, branches),
                    region,
                };
                wrap_let(bindings, case, region)
            }
            TypedKind::If(branches, otherwise) => {
                let (bindings, args) = self.hoist(args);
                let branches = branches
                    .into_iter()
                    .map(|(c, b)| (c, self.apply(b, args.clone(), result_ty.clone(), region)))
                    .collect();
                let otherwise = self.apply(*otherwise, args, result_ty.clone(), region);
                let iff = TypedExpr {
                    tipe: result_ty,
                    kind: TypedKind::If(branches, Box::new(otherwise)),
                    region,
                };
                wrap_let(bindings, iff, region)
            }
            TypedKind::Let(decls, body) => {
                // Hoist args out so a let binding can't shadow their free vars.
                let (bindings, args) = self.hoist(args);
                let body = self.apply(*body, args, result_ty.clone(), region);
                let inner = TypedExpr {
                    tipe: result_ty,
                    kind: TypedKind::Let(decls, Box::new(body)),
                    region,
                };
                wrap_let(bindings, inner, region)
            }
            _ => TypedExpr {
                tipe: result_ty,
                kind: TypedKind::Call(Box::new(func), args),
                region,
            },
        }
    }

    /// Bind each non-trivial argument to a fresh local so it evaluates once when
    /// the application is duplicated across branches; trivial arguments (a
    /// variable, literal, or reference) pass through unbound.
    fn hoist(&mut self, args: Vec<TypedExpr>) -> (Vec<TypedLetDecl>, Vec<TypedExpr>) {
        let mut bindings = Vec::new();
        let mut out = Vec::new();
        for a in args {
            if is_trivial(&a) {
                out.push(a);
            } else {
                let name = Name::from(format!("_hoist{}", self.fresh));
                self.fresh += 1;
                out.push(TypedExpr {
                    tipe: a.tipe.clone(),
                    kind: TypedKind::Local(name.clone()),
                    region: a.region,
                });
                bindings.push(TypedLetDecl::Def { name, params: Vec::new(), body: a });
            }
        }
        (bindings, out)
    }
}

/// Whether re-evaluating `e` is free of cost and effect, so it can be
/// duplicated across branches without hoisting.
fn is_trivial(e: &TypedExpr) -> bool {
    matches!(
        e.kind,
        TypedKind::Local(_)
            | TypedKind::Global(_)
            | TypedKind::Foreign(..)
            | TypedKind::Int(_)
            | TypedKind::Float(_)
            | TypedKind::Str(_)
            | TypedKind::Chr(_)
            | TypedKind::Unit
            | TypedKind::Accessor(_)
    )
}

/// Whether the function value `e` can be written out at every call of it
/// without anything being worked out more often than it was: a function, or
/// functions joined, or a function of the program given some of its arguments
/// (which does nothing until it has all it is compiled to take), with nothing
/// in it but what `is_trivial`. Narrower than `inert`: this is written out at
/// every call, so it is also to be small.
fn repeats_free(e: &TypedExpr, arity: &FxHashMap<Name, usize>) -> bool {
    match &e.kind {
        TypedKind::Lambda(..) => true,
        TypedKind::Binop(op, _, _, left, right) if matches!(op.as_str(), ">>" | "<<") => {
            repeats_free(left, arity) && repeats_free(right, arity)
        }
        TypedKind::Call(function, args) => {
            matches!(function.kind, TypedKind::Global(_) | TypedKind::Ctor(..))
                && short_of(function, args.len(), arity)
                && args.iter().all(is_trivial)
        }
        _ => is_trivial(e),
    }
}

/// Whether working `e` out does nothing that could take long, crash or not
/// end: it names things, makes a function or a value out of them, picks
/// between such by a test that is one itself, or does arithmetic. A function
/// whose body is this can be given the arguments of what the body returns as
/// parameters of its own (`Reducer::cover`): the body is then worked out at
/// each call where it was worked out once, and nobody can tell.
///
/// A call is inert only short of the arguments the function runs at. What a
/// local name or an argument is called with is not known to be, so a call of
/// one is not.
fn inert(e: &TypedExpr, arity: &FxHashMap<Name, usize>) -> bool {
    let all = |es: &[TypedExpr]| es.iter().all(|e| inert(e, arity));
    match &e.kind {
        TypedKind::Lambda(..) | TypedKind::Ctor(..) => true,
        TypedKind::Binop(op, _, _, left, right) => match op.as_str() {
            ">>" | "<<" | "+" | "-" | "*" | "/" | "//" | "&&" | "||" => inert(left, arity) && inert(right, arity),
            "<" | ">" | "<=" | ">=" | "==" | "/=" => {
                matches!(&left.tipe, can::Type::Type(home, name, _)
                    if home.as_str() == "Basics" && matches!(name.as_str(), "Int" | "Float" | "Bool")
                        || home.as_str() == "Char" && name.as_str() == "Char")
                    && inert(left, arity)
                    && inert(right, arity)
            }
            "|>" => inert(left, arity) && short_of(right, 1, arity),
            "<|" => inert(right, arity) && short_of(left, 1, arity),
            _ => false,
        },
        TypedKind::Negate(inner) | TypedKind::Access(inner, _) => inert(inner, arity),
        TypedKind::Call(function, args) => all(args) && short_of(function, args.len(), arity),
        TypedKind::List(items) => all(items),
        TypedKind::Record(fields) => fields.iter().all(|(_, value)| inert(value, arity)),
        TypedKind::Tuple(a, b, c) => {
            inert(a, arity) && inert(b, arity) && c.as_ref().map_or(true, |c| inert(c, arity))
        }
        TypedKind::If(branches, otherwise) => {
            branches.iter().all(|(test, then)| inert(test, arity) && inert(then, arity)) && inert(otherwise, arity)
        }
        TypedKind::Case(scrutinee, branches) => {
            inert(scrutinee, arity) && branches.iter().all(|(_, body)| inert(body, arity))
        }
        TypedKind::Let(decls, body) => decls.iter().all(|decl| inert_decl(decl, arity)) && inert(body, arity),
        _ => is_trivial(e),
    }
}

fn inert_decl(decl: &TypedLetDecl, arity: &FxHashMap<Name, usize>) -> bool {
    match decl {
        TypedLetDecl::Def { params, body, .. } => !params.is_empty() || inert(body, arity),
        TypedLetDecl::Recursive(defs) => defs.iter().all(|def| inert_decl(def, arity)),
        TypedLetDecl::Destruct(_, value) => inert(value, arity),
    }
}

/// Whether `function`, given `given` arguments, still waits for more before
/// any of it runs: a function of the program or a constructor by its
/// parameters, a kernel by what it takes (which is not the arrows of its type
/// where it gives back a value of any type: see `kernel_logical_arity`).
fn short_of(function: &TypedExpr, given: usize, arity: &FxHashMap<Name, usize>) -> bool {
    match &function.kind {
        TypedKind::Global(name) => given < arity.get(name).copied().unwrap_or(0),
        TypedKind::Ctor(_, _, ctor) => given <= ctor.arity as usize,
        TypedKind::Foreign(module, name) => {
            let takes = crate::generate::wasmgc::kernel_logical_arity(module.as_str(), name.as_str())
                .unwrap_or_else(|| arrows(&function.tipe));
            given < takes
        }
        TypedKind::Call(inner, args) => {
            args.iter().all(|arg| inert(arg, arity)) && short_of(inner, given + args.len(), arity)
        }
        TypedKind::Binop(op, _, _, left, right) if op.as_str() == "|>" => {
            inert(left, arity) && short_of(right, given + 1, arity)
        }
        TypedKind::Binop(op, _, _, left, right) if op.as_str() == "<|" => {
            inert(right, arity) && short_of(left, given + 1, arity)
        }
        _ => false,
    }
}

/// The arrows of a function type.
fn arrows(tipe: &can::Type) -> usize {
    let (mut count, mut tipe) = (0, tipe);
    while let can::Type::Lambda(_, to) = tipe {
        count += 1;
        tipe = to;
    }
    count
}

/// Off with `ALM_NO_WRITTEN_ARITY`: every function then gets a parameter for
/// each arrow of its type, whatever its body does first (see `inert`).
fn written_arity() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("ALM_NO_WRITTEN_ARITY").is_none())
}

/// Wrap `body` in a `let` binding `bindings`, or return it unchanged if empty.
fn wrap_let(bindings: Vec<TypedLetDecl>, body: TypedExpr, region: Region) -> TypedExpr {
    if bindings.is_empty() {
        body
    } else {
        TypedExpr {
            tipe: body.tipe.clone(),
            kind: TypedKind::Let(bindings, Box::new(body)),
            region,
        }
    }
}

/// The result type of applying a function of type `tipe` to `n` arguments:
/// peel `n` leading `->` arrows. `None` if it is not a function of that arity.
fn peel_arrows_ty(tipe: &can::Type, n: usize) -> Option<can::Type> {
    let mut t = tipe;
    for _ in 0..n {
        match t {
            can::Type::Lambda(_, b) => t = b,
            _ => return None,
        }
    }
    Some(t.clone())
}

struct Specializer<'a> {
    /// The module whose definition is being specialized (for resolving local
    /// top-level references).
    module: &'a Name,
    ctx: &'a ModuleCtx<'a>,
    project: &'a FxHashMap<Name, ModuleCtx<'a>>,
    /// Every project-level reference this specialization resolves to a concrete
    /// `Global`, recorded as an instance to compile. This drives discovery from
    /// specialization itself, so references that only become concrete after
    /// per-use-site local monomorphization (`spec_let`) are still found — a
    /// plain AST walk under the top-level substitution would leave their types
    /// polymorphic and miss the concrete instantiation.
    sink: &'a std::cell::RefCell<Vec<Instance>>,
    /// The name of every instance demanded so far.
    seen: &'a std::cell::RefCell<FxHashSet<Name>>,
    /// The top-level definition being specialized.
    owner: &'a Name,
    share: &'a Share<'a>,
}

/// One copy of a function for the instances no code can tell apart.
///
/// `Element.row` is used at every message type a program has, and each use
/// was a copy of it — and of everything it calls — that differed from the
/// others in nothing but the name of a type its code never looks at: a value
/// of a type that is a variable where the function is written is only ever
/// handed on, kept, or compared with `==`, and all of that is the same code
/// for any type that is not a number or a character (those are kept unboxed,
/// in arguments and in lists, so their instances are theirs). A program with
/// many pages was mostly such copies: 9,861 functions of 2,879 written, 70%
/// of everything monomorphization made and every later stage went through.
///
/// So where a variable of the function referred to stands for a custom type
/// declared in the program or a package, for `()`, `Never`, or a variable
/// nothing settled, the instance asked for is the one where it stands for
/// `any` instead (`shared_type`); what is kept as it is — numbers, strings,
/// lists, tuples, records, functions and what they are of — is everything a
/// back end's choice of representation looks at. A variable of an extensible
/// record or with a constraint (`number`, `comparable`, …) is not touched.
///
/// The one thing that does look at a value of unknown type is
/// `Debug.toString`, which is compiled from the type. A function that asks
/// for it at a type with `any` in it is compiled apart, once per type, as
/// before, and so is whatever hands such a function an `any` of its own:
/// that is found while compiling, and `specialize_project` starts again with
/// what was found.
struct Share<'a> {
    on: bool,
    apart: &'a FxHashSet<(Name, Name)>,
    any: can::Type,
    /// What a reference resolved to, by the name of the exact instance it
    /// asked for, and whether the type it asked at has `any` in it.
    names: std::cell::RefCell<FxHashMap<Name, (Name, bool)>>,
    /// Who hands a function a type with `any` in it. Only kept in a round
    /// that has something in `apart`: the first has no use for it.
    callers: std::cell::RefCell<FxHashMap<(Name, Name), FxHashSet<(Name, Name)>>>,
    /// The functions found to need compiling apart, this round.
    found: std::cell::RefCell<FxHashSet<(Name, Name)>>,
}

/// `ALM_NO_SHARE=1`: every instance is compiled for itself.
fn share_enabled() -> bool {
    std::env::var_os("ALM_NO_SHARE").is_none()
}

/// The home of the type that stands for any type code cannot tell from
/// another. No module is called this: a module's name starts with a capital.
const ANY_HOME: &str = "shared";

/// Types that are never `any`, whoever declares them: the ones a back end
/// knows by name.
const NEVER_ANY: [&str; 12] =
    ["Int", "Float", "Char", "String", "Bool", "List", "Array", "Dict", "Set", "Maybe", "Result", "Order"];

fn is_any(tipe: &can::Type) -> bool {
    matches!(tipe, can::Type::Type(home, _, _) if home.as_str() == ANY_HOME)
}

/// Whether `tipe` has `any` in it.
fn mentions_any(tipe: &can::Type) -> bool {
    use can::Type::*;
    match tipe {
        Var(_) | Unit => false,
        Type(home, _, args) => home.as_str() == ANY_HOME || args.iter().any(mentions_any),
        Lambda(a, b) => mentions_any(a) || mentions_any(b),
        Tuple(a, b, c) => mentions_any(a) || mentions_any(b) || c.as_deref().map_or(false, mentions_any),
        Record(fields, _) => fields.iter().any(|(_, t)| mentions_any(t)),
    }
}

/// The variables of `tipe` that are the rest of an extensible record.
fn row_variables<'t>(tipe: &'t can::Type, out: &mut Vec<&'t Name>) {
    use can::Type::*;
    match tipe {
        Var(_) | Unit => {}
        Type(_, _, args) => args.iter().for_each(|t| row_variables(t, out)),
        Lambda(a, b) => {
            row_variables(a, out);
            row_variables(b, out);
        }
        Tuple(a, b, c) => {
            row_variables(a, out);
            row_variables(b, out);
            if let Some(c) = c {
                row_variables(c, out);
            }
        }
        Record(fields, ext) => {
            out.extend(ext.as_ref());
            fields.iter().for_each(|(_, t)| row_variables(t, out));
        }
    }
}

impl<'a> Share<'a> {
    fn new(on: bool, apart: &'a FxHashSet<(Name, Name)>) -> Share<'a> {
        Share {
            on,
            apart,
            any: can::Type::Type(Name::from(ANY_HOME), Name::from("Any"), Rc::new(Vec::new())),
            names: Default::default(),
            callers: Default::default(),
            found: Default::default(),
        }
    }

    /// `tipe` with `any` for every part of it that no code compiled for a
    /// variable can tell from another, or `None` if it has no such part.
    fn shared_type(&self, tipe: &can::Type, project: &FxHashMap<Name, ModuleCtx>) -> Option<can::Type> {
        use can::Type::*;
        let child = |rc: &Rc<can::Type>, changed: &mut bool| match self.shared_type(rc, project) {
            Some(t) => {
                *changed = true;
                Rc::new(t)
            }
            None => rc.clone(),
        };
        match tipe {
            Var(name) => (!CONSTRAINT_PREFIXES.iter().any(|c| name.as_str().starts_with(c))).then(|| self.any.clone()),
            Unit => Some(self.any.clone()),
            Type(home, name, args) => {
                if home.as_str() == ANY_HOME {
                    return None;
                }
                let never = home.as_str() == "Basics" && name.as_str() == "Never";
                if never || (project.contains_key(home) && !NEVER_ANY.contains(&name.as_str())) {
                    return Some(self.any.clone());
                }
                let mut changed = false;
                let new: Vec<can::Type> = args
                    .iter()
                    .map(|arg| match self.shared_type(arg, project) {
                        Some(t) => {
                            changed = true;
                            t
                        }
                        None => arg.clone(),
                    })
                    .collect();
                changed.then(|| Type(home.clone(), name.clone(), Rc::new(new)))
            }
            Lambda(a, b) => {
                let mut changed = false;
                let (a, b) = (child(a, &mut changed), child(b, &mut changed));
                changed.then(|| Lambda(a, b))
            }
            Tuple(a, b, c) => {
                let mut changed = false;
                let (a, b) = (child(a, &mut changed), child(b, &mut changed));
                let c = c.as_ref().map(|c| child(c, &mut changed));
                changed.then(|| Tuple(a, b, c))
            }
            Record(fields, ext) => {
                let mut changed = false;
                let new: Vec<(Name, can::Type)> = fields
                    .iter()
                    .map(|(name, field)| match self.shared_type(field, project) {
                        Some(t) => {
                            changed = true;
                            (name.clone(), t)
                        }
                        None => (name.clone(), field.clone()),
                    })
                    .collect();
                changed.then(|| Record(Rc::new(new), ext.clone()))
            }
        }
    }

    /// The type the instance of a definition with type `scheme` at `tipe` is
    /// compiled at, if that is not `tipe`.
    fn shared_instance(
        &self,
        scheme: &can::Type,
        tipe: &can::Type,
        project: &FxHashMap<Name, ModuleCtx>,
    ) -> Option<can::Type> {
        if is_ground(scheme) {
            return None;
        }
        let mut subst = FxHashMap::default();
        match_type(scheme, tipe, &mut subst);
        if subst.is_empty() {
            return None;
        }
        let mut rows = Vec::new();
        row_variables(scheme, &mut rows);
        let mut changed = false;
        for (variable, bound) in subst.iter_mut() {
            if rows.contains(&variable) {
                continue;
            }
            // A constrained variable stands for a number, a string, a list
            // or a tuple of such: nothing of that is `any`, but say so.
            if CONSTRAINT_PREFIXES.iter().any(|c| variable.as_str().starts_with(c)) {
                continue;
            }
            if let Some(shared) = self.shared_type(bound, project) {
                *bound = shared;
                changed = true;
            }
        }
        changed.then(|| apply_subst(&subst, scheme))
    }

    /// `caller` refers to `callee` at a type with `any` in it.
    fn flows(&self, callee: (&Name, &Name), caller: (&Name, &Name)) {
        // Nothing is apart yet, and nothing has to be remembered: if
        // something turns out to be, the next round does the remembering.
        if self.apart.is_empty() {
            return;
        }
        let callee = (callee.0.clone(), callee.1.clone());
        let caller = (caller.0.clone(), caller.1.clone());
        if self.apart.contains(&callee) {
            // There is no instance of it for a type nobody knows: whoever
            // asks is compiled for the types it is used at as well.
            self.found.borrow_mut().insert(caller);
        } else {
            self.callers.borrow_mut().entry(callee).or_default().insert(caller);
        }
    }

    /// What has to be compiled apart that was not known to, with everything
    /// that hands such a function an `any`. `None` if there is nothing new.
    fn settle(self) -> Option<FxHashSet<(Name, Name)>> {
        let mut found = self.found.into_inner();
        let callers = self.callers.into_inner();
        let mut stack: Vec<(Name, Name)> = found.iter().cloned().collect();
        while let Some(function) = stack.pop() {
            for caller in callers.get(&function).into_iter().flatten() {
                if found.insert(caller.clone()) {
                    stack.push(caller.clone());
                }
            }
        }
        found.retain(|function| !self.apart.contains(function));
        (!found.is_empty()).then_some(found)
    }
}

impl Specializer<'_> {
    /// The concrete type of a node under a substitution.
    /// The name of the specialization of `module.name` at `tipe`, which is
    /// queued to be compiled if this is the first mention of it.
    fn demand(&self, module: &Name, name: &Name, tipe: &can::Type) -> Name {
        let exact = mangle(module, name, tipe);
        if !self.share.on {
            if self.seen.borrow_mut().insert(exact.clone()) {
                self.sink.borrow_mut().push(Instance {
                    module: module.clone(),
                    name: name.clone(),
                    tipe: tipe.clone(),
                });
            }
            return exact;
        }
        let known = self.share.names.borrow().get(&exact).cloned();
        let (mangled, any) = known.unwrap_or_else(|| {
            let apart = !self.share.apart.is_empty() && self.share.apart.contains(&(module.clone(), name.clone()));
            let shared = match self.project.get(module).and_then(|ctx| ctx.types.get(name)) {
                Some(scheme) if !apart => self.share.shared_instance(scheme, tipe, self.project),
                _ => None,
            };
            // Of the type asked at, which is the caller's: the instance
            // that answers has `any` wherever it is shared.
            let any = mentions_any(tipe);
            let (mangled, tipe) = match shared {
                Some(shared) => (mangle(module, name, &shared), shared),
                None => (exact.clone(), tipe.clone()),
            };
            if self.seen.borrow_mut().insert(mangled.clone()) {
                self.sink.borrow_mut().push(Instance { module: module.clone(), name: name.clone(), tipe });
            }
            self.share.names.borrow_mut().insert(exact, (mangled.clone(), any));
            (mangled, any)
        });
        if any {
            self.share.flows((module, name), (self.module, self.owner));
        }
        mangled
    }

    fn node_ty(&self, expr: &can::Expr, subst: &FxHashMap<Name, can::Type>) -> can::Type {
        let captured = match self.ctx.node_types.get(&expr.region) {
            Some(t) => t.clone(),
            None => {
                if std::env::var("ALM_MISSING_NODE").is_ok() {
                    eprintln!(
                        "[missing-node] {}:{}..{}:{} kind={:?}",
                        expr.region.start.row,
                        expr.region.start.col,
                        expr.region.end.row,
                        expr.region.end.col,
                        std::mem::discriminant(&expr.value)
                    );
                }
                can::Type::Unit
            }
        };
        // A `number` nothing settled is an Int here as it is in the type an
        // instance is compiled at: `Debug.toString (keep 1 [ 2, 3 ])` made
        // its list of boxed numbers, for a `keep` compiled to take a list of
        // unboxed ones (an illegal cast when it ran).
        subst_walk(subst, &captured, true).unwrap_or(captured)
    }

    fn expr(&self, expr: &can::Expr, subst: &FxHashMap<Name, can::Type>) -> TypedExpr {
        use can::Expr_::*;
        let tipe = self.node_ty(expr, subst);
        let kind = match &expr.value {
            // A `number` literal whose concrete type resolves to Float IS a
            // float (elm defaults unresolved `number` to Int, but a literal in
            // a Float position — `duration 150`, `( x, y, 0 )` — must take the
            // resolved type). Without this the caller passes an i64 where the
            // specialized callee expects a double: invalid IR when LLVM checks
            // the call, silently reinterpreted bits when it does not.
            Int(n) => match &tipe {
                can::Type::Type(home, name, _)
                    if home.as_str() == "Basics" && name.as_str() == "Float" =>
                {
                    TypedKind::Float(*n as f64)
                }
                _ => TypedKind::Int(*n),
            },
            Float(f) => TypedKind::Float(*f),
            Str(s) => TypedKind::Str(s.clone()),
            Chr(c) => TypedKind::Chr(*c),
            Unit => TypedKind::Unit,
            // WebGL shaders are JS-backend only; the native/typed path never
            // renders them. Carry the source so the node is well-formed.
            Shader(shader) => TypedKind::Str(shader.src.clone()),
            VarLocal(name) => TypedKind::Local(name.clone()),
            VarTopLevel(name) => {
                if mono_trace(name.as_str()) {
                    eprintln!(
                        "[mono {} @{}:{}] {:?}",
                        name.as_str(),
                        expr.region.start.row,
                        expr.region.start.col,
                        tipe
                    );
                }
                let synthetic_leaf = self.ctx.is_effect
                    && (name.as_str() == "command" || name.as_str() == "subscription");
                if self.ctx.defs.contains_key(name) || synthetic_leaf {
                    // Resolve to the callee's specialization (this module) at
                    // this node's concrete type. Effect-module `command`/
                    // `subscription` have no source def; they're synthesized as
                    // leaf-builders when the instance is processed.
                    TypedKind::Global(self.demand(self.module, name, &tipe))
                } else {
                    TypedKind::Local(name.clone())
                }
            }
            VarForeign(module, name) => {
                // ALM_MONO_TRACE=<name> prints every instantiation of a
                // definition during specialization (debugging aid).
                if mono_trace(name.as_str()) {
                    eprintln!(
                        "[mono {} @{}:{}] {:?}",
                        name.as_str(),
                        expr.region.start.row,
                        expr.region.start.col,
                        tipe
                    );
                }
                // Another module's port: there is no definition to specialize,
                // so keep the plain name — the same shape the module-local path
                // below produces, and what every back end recognizes as a port.
                // Mangling it would name a specialization that never exists.
                if self
                    .project
                    .get(module)
                    .map_or(false, |m| m.ports.contains(name))
                {
                    TypedKind::Local(name.clone())
                }
                // A value from another project module resolves to its
                // specialization; a built-in stays a kernel reference.
                else if self.project.contains_key(module) {
                    TypedKind::Global(self.demand(module, name, &tipe))
                } else {
                    // Compiled from the type of what it is given, which here
                    // is not known: this function is compiled once for each
                    // type it is used at (see `Share`).
                    if self.share.on && name.as_str() == "toString" && module.as_str().ends_with("Debug") && mentions_any(&tipe)
                    {
                        self.share.found.borrow_mut().insert((self.module.clone(), self.owner.clone()));
                    }
                    TypedKind::Foreign(module.clone(), name.clone())
                }
            }
            VarCtor(home, union, ctor) => {
                TypedKind::Ctor(home.clone(), union.clone(), ctor.clone())
            }
            List(items) => {
                TypedKind::List(items.iter().map(|e| self.expr(e, subst)).collect())
            }
            Negate(inner) => TypedKind::Negate(Box::new(self.expr(inner, subst))),
            Binop(op, home, func, l, r) => {
                let lt = self.expr(l, subst);
                let rt = self.expr(r, subst);
                if is_native_binop(op.as_str()) {
                    TypedKind::Binop(
                        op.clone(),
                        home.clone(),
                        func.clone(),
                        Box::new(lt),
                        Box::new(rt),
                    )
                } else {
                    // A custom operator (e.g. elm/parser's `|=`, `|.`) is sugar
                    // for applying its resolving function to both operands. The
                    // typed backend's `gen_binop` only knows the numeric and
                    // comparison built-ins, so lower everything else to a plain
                    // call — which also lets the specializer discover the
                    // operator's function like any other reference.
                    let func_ty = can::Type::Lambda(
                        Rc::new(lt.tipe.clone()),
                        Rc::new(can::Type::Lambda(
                            Rc::new(rt.tipe.clone()),
                            Rc::new(tipe.clone()),
                        )),
                    );
                    let callee_kind = if self.project.contains_key(home) {
                        TypedKind::Global(self.demand(home, func, &func_ty))
                    } else {
                        TypedKind::Foreign(home.clone(), func.clone())
                    };
                    let callee = TypedExpr {
                        tipe: func_ty,
                        kind: callee_kind,
                        region: expr.region,
                    };
                    TypedKind::Call(Box::new(callee), vec![lt, rt])
                }
            }
            Lambda(args, body) => {
                // The lambda node's type is arg1 -> .. -> argN -> body; peel
                // it to type each parameter.
                let mut params = Vec::new();
                let mut remaining = tipe.clone();
                for arg in args {
                    match remaining {
                        can::Type::Lambda(a, b) => {
                            params.push((arg.clone(), (*a).clone()));
                            remaining = (*b).clone();
                        }
                        other => {
                            params.push((arg.clone(), other.clone()));
                            remaining = other;
                        }
                    }
                }
                let mut body_expr = self.expr(body, subst);
                // A closure's compiled arity must equal its type's total arrow
                // count: whoever applies it (see `apply_closure_curried`) passes
                // one argument per arrow, so a closure carrying fewer parameters
                // than arrows would read past its arguments and return garbage.
                //
                // (1) Flatten directly-nested lambdas -- `\a -> \b -> e` becomes
                //     `\a b -> e` -- exactly as Elm collapses curried lambdas.
                //     Only syntactic nesting is merged; a `let`/`if` between the
                //     arrows leaves the inner lambda in place, preserving when
                //     its body runs.
                while let TypedKind::Lambda(inner_params, inner_body) = body_expr.kind {
                    params.extend(inner_params);
                    body_expr = *inner_body;
                }
                // (2) Arrows the parameters do not yet cover -- point-free
                //     tails such as `\_ -> identity` -- get parameters where
                //     that repeats nothing (`Reducer::cover`), which goes by
                //     the body's type: the arrows that are left.
                let mut covered = tipe.clone();
                for _ in 0..params.len() {
                    match covered {
                        can::Type::Lambda(_, b) => covered = (*b).clone(),
                        other => {
                            covered = other;
                            break;
                        }
                    }
                }
                if matches!(covered, can::Type::Lambda(..)) {
                    body_expr.tipe = covered;
                }
                TypedKind::Lambda(params, Box::new(body_expr))
            }
            Call(func, args) => TypedKind::Call(
                Box::new(self.expr(func, subst)),
                args.iter().map(|e| self.expr(e, subst)).collect(),
            ),
            If(branches, otherwise) => TypedKind::If(
                branches
                    .iter()
                    .map(|(c, b)| (self.expr(c, subst), self.expr(b, subst)))
                    .collect(),
                Box::new(self.expr(otherwise, subst)),
            ),
            Let(decls, body) => self.spec_let(decls, body, subst),
            Case(scrutinee, branches) => TypedKind::Case(
                Box::new(self.expr(scrutinee, subst)),
                branches
                    .iter()
                    .map(|(p, b)| (p.clone(), self.expr(b, subst)))
                    .collect(),
            ),
            Accessor(field) => TypedKind::Accessor(field.clone()),
            Access(record, field) => {
                TypedKind::Access(Box::new(self.expr(record, subst)), field.value.clone())
            }
            Update(record, fields) => TypedKind::Update(
                Box::new(self.expr(record, subst)),
                fields
                    .iter()
                    .map(|(n, v)| (n.value.clone(), self.expr(v, subst)))
                    .collect(),
            ),
            Record(fields) => TypedKind::Record(
                fields
                    .iter()
                    .map(|(n, v)| (n.value.clone(), self.expr(v, subst)))
                    .collect(),
            ),
            Tuple(a, b, rest) => TypedKind::Tuple(
                Box::new(self.expr(a, subst)),
                Box::new(self.expr(b, subst)),
                rest.first().map(|c| Box::new(self.expr(c, subst))),
            ),
        };
        TypedExpr {
            tipe,
            kind,
            region: expr.region,
        }
    }

    fn let_decl(
        &self,
        decl: &can::LetDecl,
        subst: &FxHashMap<Name, can::Type>,
    ) -> TypedLetDecl {
        match decl {
            // `f = adder (sum xs)`: a value that is a function, worked out
            // once, where it is written. As a function of the argument still
            // to come (which is what `local_def_params_body` makes of it) it
            // was worked out again at every call, `sum xs` and all, and never
            // if it was not called. A lambda is the function it says.
            can::LetDecl::Def(def)
                if def.args.is_empty() && !matches!(def.body.value, can::Expr_::Lambda(..)) =>
            {
                TypedLetDecl::Def {
                    name: def.name.value.clone(),
                    params: Vec::new(),
                    body: self.expr(&def.body, subst),
                }
            }
            can::LetDecl::Def(def) => {
                let (params, body) = self.local_def_params_body(def, subst);
                TypedLetDecl::Def {
                    name: def.name.value.clone(),
                    params,
                    body,
                }
            }
            can::LetDecl::Recursive(defs) => TypedLetDecl::Recursive(
                defs.iter()
                    .map(|def| {
                        let (params, body) = self.local_def_params_body(def, subst);
                        TypedLetDecl::Def {
                            name: def.name.value.clone(),
                            params,
                            body,
                        }
                    })
                    .collect(),
            ),
            can::LetDecl::Destruct(pattern, value) => {
                TypedLetDecl::Destruct(pattern.clone(), self.expr(value, subst))
            }
        }
    }

    /// Specialize a `let` block.
    ///
    /// A local `let` function that is *polymorphic in the enclosing context*
    /// (its recorded type still has a free type variable after the enclosing
    /// substitution) cannot be laid out concretely from a single copy: its
    /// parameters would fall back to the boxed `Ref` layout while call sites
    /// pass concrete unboxed values. So such a function is specialized *per
    /// use-site type*, exactly as top-level functions are — one copy per
    /// distinct concrete instantiation, each with concrete parameter/return
    /// layouts — and every reference is routed to the matching copy by name.
    ///
    /// Monomorphic locals (and any local whose type is already concrete here)
    /// keep the ordinary single-copy behaviour.
    fn spec_let(
        &self,
        decls: &[can::LetDecl],
        body: &can::Expr,
        subst: &FxHashMap<Name, can::Type>,
    ) -> TypedKind {
        // Identify the polymorphic-in-context local *functions* in this block:
        // name -> (definition, its generic recorded type, whether recursive).
        struct PolyLocal<'a> {
            def: &'a can::Def,
            generic: can::Type,
            recursive: bool,
        }
        let mut polys: FxHashMap<Name, PolyLocal> = FxHashMap::default();
        let mut poly_index: FxHashMap<usize, Vec<Name>> = FxHashMap::default();
        for (i, decl) in decls.iter().enumerate() {
            // Any local binding whose type is polymorphic in context needs
            // per-use-site specialization -- including a *point-free* one
            // (zero args), e.g. `f = List.sort << g`. Compiling such a
            // binding once under the enclosing substitution leaves its type
            // variable free, producing a boxed (`Ref`) specialization of the
            // functions it composes; a concrete unboxed call site then reads
            // those values at the wrong layout. The `type_has_free_tyvar`
            // check below filters out monomorphic values (`x = 5`).
            //
            // A `Recursive` group registers EVERY member — including mutual
            // recursion (Form.Tree's `walkTree`/`mapGroupItem`): compiling a
            // mutual group once under the enclosing substitution has the same
            // wrong-layout consequence, and the members must specialize
            // together since they call each other.
            let group: Vec<(&can::Def, bool)> = match decl {
                can::LetDecl::Def(def) => vec![(def, false)],
                // KNOWN GAP: a lambda-style member (`f = \x -> ...`,
                // empty `def.args`) skips the whole group. Admitting such
                // members by TYPE was tried TWICE (incl. after the
                // runtime-merge GC fix) and reliably breaks
                // elm-monocle/elm-statecharts/intervals — zero-arg member
                // specialization (local_def_params_body eta-normalization
                // or downstream assembly) needs real work first.
                can::LetDecl::Recursive(defs)
                    if !defs.is_empty() && defs.iter().all(|d| !d.args.is_empty()) =>
                {
                    defs.iter().map(|d| (d, true)).collect()
                }
                _ => continue,
            };
            let mut members: Vec<(&can::Def, bool, can::Type)> = Vec::new();
            let mut any_poly = false;
            let mut complete = true;
            for (def, recursive) in &group {
                let Some(generic) = self.ctx.node_types.get(&def.name.region) else {
                    complete = false;
                    break;
                };
                let subbed = apply_subst(subst, generic);
                // A single definition keeps the wider rule (number vars count —
                // see type_has_free_tyvar's comment); a MUTUAL group only
                // specializes for genuine type variables (see
                // type_has_free_named_tyvar).
                let is_poly = if group.len() == 1 {
                    type_has_free_tyvar(&subbed)
                } else {
                    type_has_free_named_tyvar(&subbed)
                };
                if is_poly {
                    any_poly = true;
                }
                members.push((def, *recursive, generic.clone()));
            }
            if !complete || !any_poly {
                continue;
            }
            let mut names = Vec::new();
            for (def, recursive, generic) in members {
                names.push(def.name.value.clone());
                polys.insert(
                    def.name.value.clone(),
                    PolyLocal {
                        def,
                        generic,
                        recursive,
                    },
                );
            }
            poly_index.insert(i, names);
        }

        // No polymorphic locals: ordinary specialization.
        if polys.is_empty() {
            return TypedKind::Let(
                decls.iter().map(|d| self.let_decl(d, subst)).collect(),
                Box::new(self.expr(body, subst)),
            );
        }

        let poly_names: FxHashSet<Name> = polys.keys().cloned().collect();

        // Produce the non-poly decls (in place, keyed by index) and the body.
        let mut nonpoly: FxHashMap<usize, TypedLetDecl> = FxHashMap::default();
        for (i, decl) in decls.iter().enumerate() {
            if poly_index.contains_key(&i) {
                continue;
            }
            nonpoly.insert(i, self.let_decl(decl, subst));
        }
        let mut body_t = self.expr(body, subst);

        // Fixpoint: discover every concrete instantiation of each poly local,
        // building one specialized copy per distinct type. Seed from the body
        // and the non-poly decls; each specialized body is scanned in turn so
        // recursion and poly-to-poly calls are covered.
        let mut queue: Vec<(Name, can::Type)> = Vec::new();
        {
            let mut masked = FxHashSet::default();
            scan_local_uses(&body_t, &poly_names, &mut masked, &mut queue);
            // In declaration order, NOT `nonpoly.values()`. This seeds the
            // worklist below, whose order decides the order a poly local's
            // specialized copies are emitted in — so iterating the map made the
            // compiler's output depend on the process's hash seed. Two runs of
            // the same binary on the same source emitted the same functions in
            // different orders, which is a reproducible-build bug and made
            // "did that change the output?" impossible to answer by comparison.
            for i in 0..decls.len() {
                if let Some(d) = nonpoly.get(&i) {
                    scan_decl_uses(d, &poly_names, &mut queue);
                }
            }
        }
        let mut seen: FxHashSet<String> = FxHashSet::default();
        let mut spec_decls: FxHashMap<String, TypedLetDecl> = FxHashMap::default();
        let mut per_name: FxHashMap<Name, Vec<Name>> = FxHashMap::default();
        let mut qi = 0;
        while qi < queue.len() {
            let (name, ty) = queue[qi].clone();
            qi += 1;
            let mangled = mangle_local(&name, &ty);
            if !seen.insert(mangled.to_string()) {
                continue;
            }
            let poly = &polys[&name];
            let g_sub = apply_subst(subst, &poly.generic);
            if speclet_trace() {
                eprintln!(
                    "[speclet {}] use-ty={:?}\n   g_sub={:?}\n   mangled={}",
                    name.as_str(), ty, g_sub, mangled.as_str()
                );
            }
            let mut subst_i = subst.clone();
            match_type(&g_sub, &ty, &mut subst_i);
            let (params, spec_body) = self.local_def_params_body(poly.def, &subst_i);
            {
                let mut masked = FxHashSet::default();
                scan_local_uses(&spec_body, &poly_names, &mut masked, &mut queue);
            }
            let inner = TypedLetDecl::Def {
                name: mangled.clone(),
                params,
                body: spec_body,
            };
            spec_decls.insert(mangled.to_string(), inner);
            per_name.entry(name).or_default().push(mangled);
        }

        // Assemble the output decls, preserving the original order: each poly
        // local expands in place into its specialized copies; a poly local with
        // no discovered use falls back to the ordinary single copy.
        let mut out_decls: Vec<TypedLetDecl> = Vec::new();
        let mut specialized: FxHashSet<Name> = FxHashSet::default();
        for (i, decl) in decls.iter().enumerate() {
            match poly_index.get(&i) {
                Some(names) => {
                    let mut copies: Vec<TypedLetDecl> = Vec::new();
                    for name in names {
                        if let Some(mangleds) = per_name.get(name) {
                            for m in mangleds {
                                copies.push(spec_decls.remove(m.as_str()).unwrap());
                            }
                        }
                    }
                    if copies.is_empty() {
                        // No discovered use of any member: ordinary single copy.
                        out_decls.push(self.let_decl(decl, subst));
                        continue;
                    }
                    for name in names {
                        if per_name.get(name).map_or(false, |ms| !ms.is_empty()) {
                            specialized.insert(name.clone());
                        }
                    }
                    let recursive = names
                        .first()
                        .map_or(false, |n| polys[n].recursive);
                    if !recursive {
                        out_decls.extend(copies);
                    } else if names.len() > 1 {
                        // A MUTUAL group: all specialized copies go into ONE
                        // Recursive decl so every copy sees every other (they
                        // reference each other's mangled names, and
                        // let-bindings otherwise scope sequentially).
                        out_decls.push(TypedLetDecl::Recursive(copies));
                    } else {
                        // A single self-recursive local: its copies never
                        // reference each other, so each stays its own
                        // singleton group (the mutual-group machinery's
                        // heavier env layout is unnecessary and was observed
                        // to miscompile independent copies bundled together).
                        for c in copies {
                            out_decls.push(TypedLetDecl::Recursive(vec![c]));
                        }
                    }
                }
                None => out_decls.push(nonpoly.remove(&i).unwrap()),
            }
        }

        // Route every use of a specialized local to the copy for its concrete
        // type. `emitted` guards against rewriting to a copy that (defensively)
        // does not exist.
        let emitted: FxHashSet<String> = seen;
        {
            let mut masked = FxHashSet::default();
            rewrite_local_uses(&mut body_t, &specialized, &emitted, &mut masked);
        }
        for d in out_decls.iter_mut() {
            rewrite_decl_uses(d, &specialized, &emitted);
        }

        TypedKind::Let(out_decls, Box::new(body_t))
    }

    /// Peel a `let`-bound definition's parameter types off its recorded
    /// function type (captured at `def.name.region` by the checker), applying
    /// the enclosing substitution. Falls back to `Unit` when the type is
    /// unavailable or under-applied (a non-function value binding).
    /// Peel a local definition's declared parameters off its (substituted)
    /// recorded function type and eta-normalize the shortfall.
    ///
    /// If the type has more arrows than the definition has parameters -- a
    /// point-free local such as `insertOrFail newName = Result.andThen (...)`
    /// whose type is `String -> Result -> Result` -- append one synthetic
    /// parameter per uncovered arrow and apply the body to them, so the
    /// compiled arity equals the type's arrow count. This mirrors the
    /// top-level eta-normalization in `specialize_project`. Higher-order
    /// kernels (`List.foldl`, `List.concatMap`, ...) and closure application
    /// pass one argument per arrow; a compiled shortfall would apply the local
    /// with more arguments than it has parameters and read past the closure
    /// (previously a memory-corrupting arity mismatch).
    fn local_def_params_body(
        &self,
        def: &can::Def,
        subst: &FxHashMap<Name, can::Type>,
    ) -> (Vec<(can::Pattern, can::Type)>, TypedExpr) {
        let mut remaining = self
            .ctx
            .node_types
            .get(&def.name.region)
            .map(|t| apply_subst(subst, t));
        let mut params: Vec<(can::Pattern, can::Type)> = Vec::new();
        for arg in &def.args {
            let ty = match remaining.take() {
                Some(can::Type::Lambda(a, b)) => {
                    remaining = Some((*b).clone());
                    (*a).clone()
                }
                other => {
                    remaining = other;
                    can::Type::Unit
                }
            };
            params.push((arg.clone(), ty));
        }
        let mut body = self.expr(&def.body, subst);
        // `f = \x -> e` and `f a = \b -> e` are the functions they say.
        while let TypedKind::Lambda(more, inner) = body.kind {
            for _ in &more {
                if let Some(can::Type::Lambda(_, b)) = remaining {
                    remaining = Some((*b).clone());
                }
            }
            params.extend(more);
            body = *inner;
        }
        // The arrows that are left are the body's (`Reducer::cover`).
        if let Some(rest @ can::Type::Lambda(..)) = remaining {
            body.tipe = rest;
        }
        (params, body)
    }
}

/// The constraint-class prefixes of Elm's super-type variables. Treated by
/// class rather than spelling where it matters: `alpha_normalize` mangles them
/// by class, and `type_has_free_named_tyvar` ignores them.
const CONSTRAINT_PREFIXES: [&str; 4] = ["number", "comparable", "appendable", "compappend"];

/// Whether `tipe` contains a type variable that `var_is_free` accepts, or an
/// open record (a free row variable, whose concrete field set — and therefore
/// the sorted offsets a record access compiles to — is not yet known).
fn type_has_free_var(tipe: &can::Type, var_is_free: &impl Fn(&Name) -> bool) -> bool {
    use can::Type::*;
    match tipe {
        Var(name) => var_is_free(name),
        Lambda(a, b) => type_has_free_var(a, var_is_free) || type_has_free_var(b, var_is_free),
        Type(_, _, args) => args.iter().any(|t| type_has_free_var(t, var_is_free)),
        Tuple(a, b, c) => {
            type_has_free_var(a, var_is_free)
                || type_has_free_var(b, var_is_free)
                || c.as_ref().map_or(false, |c| type_has_free_var(c, var_is_free))
        }
        Record(fields, ext) => {
            ext.is_some() || fields.iter().any(|(_, t)| type_has_free_var(t, var_is_free))
        }
        Unit => false,
    }
}

/// Like [`type_has_free_tyvar`], but `number`/`comparable`-style super
/// variables do not count. Used to gate MUTUAL-group specialization: a group
/// that is polymorphic only in `number` compiled correctly before group
/// specialization existed (every use defaults to Int uniformly), and
/// specializing such groups interacts badly with the top-level number-default
/// fixpoint (Int/Float instantiations of the group members enqueue each other
/// unboundedly). A genuinely-polymorphic group (a real type variable) is the
/// case group specialization exists to fix.
fn type_has_free_named_tyvar(tipe: &can::Type) -> bool {
    type_has_free_var(tipe, &|n| {
        !CONSTRAINT_PREFIXES.iter().any(|p| n.as_str().starts_with(p))
    })
}

/// Whether `tipe` has any free variable at all. `number` variables count: a
/// generalized local used at both Int and Float (or pinned to Float only by a
/// LATER consumer) needs one copy per numeric instantiation, because natively
/// Int and Float have different layouts (on JS they share one representation).
fn type_has_free_tyvar(tipe: &can::Type) -> bool {
    type_has_free_var(tipe, &|_| true)
}

/// Operators the typed backend generates inline (pipes, composition, cons,
/// append, boolean, equality, and the numeric/ordering built-ins). Any other
/// operator is a library-defined function and is lowered to a plain call.
fn is_native_binop(op: &str) -> bool {
    matches!(
        op,
        "|>" | "<|"
            | "<<"
            | ">>"
            | "::"
            | "++"
            | "&&"
            | "||"
            | "=="
            | "/="
            | "+"
            | "-"
            | "*"
            | "/"
            | "//"
            | "^"
            | "<"
            | "<="
            | ">"
            | ">="
    )
}

/// The mangled name of a local specialization: the source name plus its
/// concrete type, mirroring [`mangle`] for top-level functions.
fn mangle_local(name: &Name, tipe: &can::Type) -> Name {
    let mut out = String::with_capacity(48);
    out.push_str(name.as_str());
    out.push('$');
    write_type_name(tipe, &mut out);
    Name::from(out)
}

/// The names a pattern binds (used to detect shadowing of a specialized local).
fn pattern_bound_names(pattern: &can::Pattern, out: &mut Vec<Name>) {
    use can::Pattern_::*;
    match &pattern.value {
        Var(name) => out.push(name.clone()),
        Alias(inner, name) => {
            pattern_bound_names(inner, out);
            out.push(name.value.clone());
        }
        Record(fields) => out.extend(fields.iter().map(|f| f.value.clone())),
        Tuple(a, b, rest) => {
            pattern_bound_names(a, out);
            pattern_bound_names(b, out);
            rest.iter().for_each(|p| pattern_bound_names(p, out));
        }
        Ctor(_, _, _, args) => args.iter().for_each(|p| pattern_bound_names(p, out)),
        List(items) => items.iter().for_each(|p| pattern_bound_names(p, out)),
        Cons(h, t) => {
            pattern_bound_names(h, out);
            pattern_bound_names(t, out);
        }
        Anything | Unit | Chr(_) | Str(_) | Int(_) => {}
    }
}

/// The names a `let` block's declarations bind at block scope (def names and
/// destructure-pattern names) — the set an inner block shadows.
fn decl_bound_names(decls: &[TypedLetDecl], out: &mut Vec<Name>) {
    for decl in decls {
        match decl {
            TypedLetDecl::Def { name, .. } => out.push(name.clone()),
            TypedLetDecl::Recursive(defs) => decl_bound_names(defs, out),
            TypedLetDecl::Destruct(pattern, _) => pattern_bound_names(pattern, out),
        }
    }
}

/// Run `f` with the poly-local names bound by `binders` masked (shadowed) in
/// `masked`, restoring the mask afterwards.
fn with_masked<R>(
    binders: &[Name],
    poly: &FxHashSet<Name>,
    masked: &mut FxHashSet<Name>,
    f: impl FnOnce(&mut FxHashSet<Name>) -> R,
) -> R {
    let added: Vec<Name> = binders
        .iter()
        .filter(|n| poly.contains(*n) && masked.insert((*n).clone()))
        .cloned()
        .collect();
    let r = f(masked);
    for n in added {
        masked.remove(&n);
    }
    r
}

/// Collect uses of any poly-local `name` in a typed expression as
/// `(name, concrete type at the use)`, skipping references shadowed by an
/// inner binder that rebinds the name.
fn scan_local_uses(
    e: &TypedExpr,
    poly: &FxHashSet<Name>,
    masked: &mut FxHashSet<Name>,
    out: &mut Vec<(Name, can::Type)>,
) {
    use TypedKind::*;
    match &e.kind {
        Local(n) => {
            if poly.contains(n) && !masked.contains(n) {
                out.push((n.clone(), e.tipe.clone()));
            }
        }
        Int(_) | Float(_) | Str(_) | Chr(_) | Unit | Global(_) | Foreign(..) | Ctor(..)
        | Accessor(_) => {}
        Negate(x) | Access(x, _) => scan_local_uses(x, poly, masked, out),
        List(xs) => xs.iter().for_each(|x| scan_local_uses(x, poly, masked, out)),
        Binop(_, _, _, l, r) => {
            scan_local_uses(l, poly, masked, out);
            scan_local_uses(r, poly, masked, out);
        }
        Call(f, args) => {
            scan_local_uses(f, poly, masked, out);
            args.iter().for_each(|a| scan_local_uses(a, poly, masked, out));
        }
        If(branches, otherwise) => {
            for (c, b) in branches {
                scan_local_uses(c, poly, masked, out);
                scan_local_uses(b, poly, masked, out);
            }
            scan_local_uses(otherwise, poly, masked, out);
        }
        Update(r, fields) => {
            scan_local_uses(r, poly, masked, out);
            fields.iter().for_each(|(_, v)| scan_local_uses(v, poly, masked, out));
        }
        Record(fields) => fields.iter().for_each(|(_, v)| scan_local_uses(v, poly, masked, out)),
        Tuple(a, b, c) => {
            scan_local_uses(a, poly, masked, out);
            scan_local_uses(b, poly, masked, out);
            if let Some(c) = c {
                scan_local_uses(c, poly, masked, out);
            }
        }
        Lambda(params, body) => {
            let mut binders = Vec::new();
            for (p, _) in params {
                pattern_bound_names(p, &mut binders);
            }
            with_masked(&binders, poly, masked, |m| scan_local_uses(body, poly, m, out));
        }
        Case(scrut, branches) => {
            scan_local_uses(scrut, poly, masked, out);
            for (p, b) in branches {
                let mut binders = Vec::new();
                pattern_bound_names(p, &mut binders);
                with_masked(&binders, poly, masked, |m| scan_local_uses(b, poly, m, out));
            }
        }
        Let(decls, body) => {
            let mut binders = Vec::new();
            decl_bound_names(decls, &mut binders);
            with_masked(&binders, poly, masked, |m| {
                for d in decls {
                    scan_decl_uses_masked(d, poly, m, out);
                }
                scan_local_uses(body, poly, m, out);
            });
        }
    }
}

/// Scan a decl's sub-expressions for poly-local uses (top-level entry; the
/// block's own binders are assumed already masked by the caller).
fn scan_decl_uses(
    decl: &TypedLetDecl,
    poly: &FxHashSet<Name>,
    out: &mut Vec<(Name, can::Type)>,
) {
    let mut masked = FxHashSet::default();
    scan_decl_uses_masked(decl, poly, &mut masked, out);
}

fn scan_decl_uses_masked(
    decl: &TypedLetDecl,
    poly: &FxHashSet<Name>,
    masked: &mut FxHashSet<Name>,
    out: &mut Vec<(Name, can::Type)>,
) {
    match decl {
        TypedLetDecl::Def { params, body, .. } => {
            let mut binders = Vec::new();
            for (p, _) in params {
                pattern_bound_names(p, &mut binders);
            }
            with_masked(&binders, poly, masked, |m| scan_local_uses(body, poly, m, out));
        }
        TypedLetDecl::Recursive(defs) => {
            for d in defs {
                scan_decl_uses_masked(d, poly, masked, out);
            }
        }
        TypedLetDecl::Destruct(_, value) => scan_local_uses(value, poly, masked, out),
    }
}

/// Rewrite every use of a specialized local to the mangled copy for the use's
/// concrete type, respecting shadowing. `emitted` is the set of copies that
/// actually exist; a use whose copy is missing is left untouched.
fn rewrite_local_uses(
    e: &mut TypedExpr,
    specialized: &FxHashSet<Name>,
    emitted: &FxHashSet<String>,
    masked: &mut FxHashSet<Name>,
) {
    use TypedKind::*;
    let tipe = e.tipe.clone();
    match &mut e.kind {
        Local(n) => {
            if specialized.contains(n) && !masked.contains(n) {
                let m = mangle_local(n, &tipe);
                if emitted.contains(m.as_str()) {
                    *n = m;
                } else {
                    // The use is at a type carrying a free variable the fixpoint
                    // never instantiated concretely (e.g. a phantom `state` param:
                    // `done` returns `P.Done x : Step state a` for ANY state). Such
                    // a variable can't affect the value's layout — a layout-relevant
                    // one would have been constrained and seen — so any existing
                    // specialization of `n` is runtime-compatible (all boxed eqref
                    // in wasm-gc). Route to one so the reference resolves instead of
                    // dangling. (A package whose exact mangle IS emitted never
                    // reaches this branch, so it can't regress a working build.)
                    let prefix = format!("{}$", n.as_str());
                    if let Some(any) = emitted.iter().find(|e| e.starts_with(&prefix)) {
                        *n = Name::from(any.as_str());
                    }
                }
            }
        }
        Int(_) | Float(_) | Str(_) | Chr(_) | Unit | Global(_) | Foreign(..) | Ctor(..)
        | Accessor(_) => {}
        Negate(x) | Access(x, _) => rewrite_local_uses(x, specialized, emitted, masked),
        List(xs) => xs
            .iter_mut()
            .for_each(|x| rewrite_local_uses(x, specialized, emitted, masked)),
        Binop(_, _, _, l, r) => {
            rewrite_local_uses(l, specialized, emitted, masked);
            rewrite_local_uses(r, specialized, emitted, masked);
        }
        Call(f, args) => {
            rewrite_local_uses(f, specialized, emitted, masked);
            args.iter_mut()
                .for_each(|a| rewrite_local_uses(a, specialized, emitted, masked));
        }
        If(branches, otherwise) => {
            for (c, b) in branches.iter_mut() {
                rewrite_local_uses(c, specialized, emitted, masked);
                rewrite_local_uses(b, specialized, emitted, masked);
            }
            rewrite_local_uses(otherwise, specialized, emitted, masked);
        }
        Update(r, fields) => {
            rewrite_local_uses(r, specialized, emitted, masked);
            fields
                .iter_mut()
                .for_each(|(_, v)| rewrite_local_uses(v, specialized, emitted, masked));
        }
        Record(fields) => fields
            .iter_mut()
            .for_each(|(_, v)| rewrite_local_uses(v, specialized, emitted, masked)),
        Tuple(a, b, c) => {
            rewrite_local_uses(a, specialized, emitted, masked);
            rewrite_local_uses(b, specialized, emitted, masked);
            if let Some(c) = c {
                rewrite_local_uses(c, specialized, emitted, masked);
            }
        }
        Lambda(params, body) => {
            let mut binders = Vec::new();
            for (p, _) in params.iter() {
                pattern_bound_names(p, &mut binders);
            }
            with_masked(&binders, specialized, masked, |m| {
                rewrite_local_uses(body, specialized, emitted, m)
            });
        }
        Case(scrut, branches) => {
            rewrite_local_uses(scrut, specialized, emitted, masked);
            for (p, b) in branches.iter_mut() {
                let mut binders = Vec::new();
                pattern_bound_names(p, &mut binders);
                with_masked(&binders, specialized, masked, |m| {
                    rewrite_local_uses(b, specialized, emitted, m)
                });
            }
        }
        Let(decls, body) => {
            let mut binders = Vec::new();
            decl_bound_names(decls, &mut binders);
            with_masked(&binders, specialized, masked, |m| {
                for d in decls.iter_mut() {
                    rewrite_decl_uses_masked(d, specialized, emitted, m);
                }
                rewrite_local_uses(body, specialized, emitted, m);
            });
        }
    }
}

/// Rewrite uses within a decl. The decl's own recursive name is intentionally
/// *not* masked: a self-reference must route to this same specialized copy.
fn rewrite_decl_uses(
    decl: &mut TypedLetDecl,
    specialized: &FxHashSet<Name>,
    emitted: &FxHashSet<String>,
) {
    let mut masked = FxHashSet::default();
    rewrite_decl_uses_masked(decl, specialized, emitted, &mut masked);
}

fn rewrite_decl_uses_masked(
    decl: &mut TypedLetDecl,
    specialized: &FxHashSet<Name>,
    emitted: &FxHashSet<String>,
    masked: &mut FxHashSet<Name>,
) {
    match decl {
        TypedLetDecl::Def { params, body, .. } => {
            let mut binders = Vec::new();
            for (p, _) in params.iter() {
                pattern_bound_names(p, &mut binders);
            }
            with_masked(&binders, specialized, masked, |m| {
                rewrite_local_uses(body, specialized, emitted, m)
            });
        }
        TypedLetDecl::Recursive(defs) => {
            for d in defs {
                rewrite_decl_uses_masked(d, specialized, emitted, masked);
            }
        }
        TypedLetDecl::Destruct(_, value) => {
            rewrite_local_uses(value, specialized, emitted, masked)
        }
    }
}

/// Structural nesting depth of a type — the watchdog metric for runaway
/// specialization (polymorphic recursion instantiates `Deque (Buffer^n a)`
/// for unbounded n; genuine programs stay shallow).
fn type_depth(tipe: &can::Type) -> usize {
    use can::Type::*;
    match tipe {
        Var(_) | Unit => 1,
        Lambda(a, b) => 1 + type_depth(a).max(type_depth(b)),
        Type(_, _, args) => 1 + args.iter().map(type_depth).max().unwrap_or(0),
        Tuple(a, b, c) => {
            1 + type_depth(a)
                .max(type_depth(b))
                .max(c.as_deref().map(type_depth).unwrap_or(0))
        }
        Record(fields, _) => 1 + fields.iter().map(|(_, t)| type_depth(t)).max().unwrap_or(0),
    }
}

/// Mangle a `(module, name, concrete type)` triple into a unique symbol.
/// The module qualifier keeps specializations from different modules distinct;
/// see [`write_mangled`] for the type encoding and why it must be injective.
pub fn mangle(module: &Name, name: &Name, tipe: &can::Type) -> Name {
    let mut out = String::with_capacity(64);
    out.push_str(module.as_str());
    out.push('$');
    out.push_str(name.as_str());
    out.push('$');
    write_type_name(tipe, &mut out);
    Name::from(out)
}

/// Append what stands for `tipe` in a mangled name.
///
/// `write_mangled` spells a type out in full, and a specialization is named
/// once per reference to it: on a real application the names averaged two
/// kilobytes and ran to ninety, and writing, hashing and comparing them was
/// half of monomorphization. The spelling is only ever an identity, though —
/// nothing reads it back — so a type with no free variable in it is given a
/// number instead (`TypeIds`), found by the address of its parts when those
/// have been seen before, which after `subst_shared` they nearly always have.
///
/// A type that still has a variable is spelled out as before: its variables
/// are numbered across the whole type, so no part of it has a name of its own.
/// These are a percent or two of the specializations.
fn write_type_name(tipe: &can::Type, out: &mut String) {
    let named = TYPE_IDS.with(|ids| {
        let mut ids = ids.borrow_mut();
        match ids.id_of(tipe) {
            Some(id) => {
                ids.table.write(id, out);
                true
            }
            None => false,
        }
    });
    if !named {
        write_mangled(tipe, &mut Vec::new(), out);
    }
}

thread_local! {
    /// The types named so far in this thread's current `specialize_project`.
    static TYPE_IDS: std::cell::RefCell<TypeIds> = std::cell::RefCell::new(TypeIds::default());
}

/// Whether `tipe` has no variable in it, remembered by the address of what
/// it is made of (so only between `FreshTypeIds::new` and its drop).
fn is_ground(tipe: &can::Type) -> bool {
    TYPE_IDS.with(|ids| {
        let mut ids = ids.borrow_mut();
        ids.active && ids.is_ground(tipe)
    })
}

/// Starts the type numbering afresh for a program, and lets go of it after:
/// the table keeps every type it has looked at alive.
struct FreshTypeIds;

impl FreshTypeIds {
    fn new() -> FreshTypeIds {
        // Sized for a program of some size at the start: growing them a
        // doubling at a time was 5% of monomorphization.
        let slots = 1 << 15;
        TYPE_IDS.with(|ids| {
            *ids.borrow_mut() = TypeIds {
                active: true,
                seen: FxHashMap::with_capacity_and_hasher(slots, Default::default()),
                ground: FxHashMap::with_capacity_and_hasher(slots, Default::default()),
                ..TypeIds::default()
            }
        });
        FreshTypeIds
    }
}

impl Drop for FreshTypeIds {
    fn drop(&mut self) {
        TYPE_IDS.with(|ids| *ids.borrow_mut() = TypeIds::default());
    }
}

/// One number per variable-free type, where two types get the same number
/// exactly when `write_mangled` would spell them the same: a `number`
/// variable is `Int`, the other constrained variables stand for their class,
/// a record's fields are in name order and its extension is not looked at.
#[derive(Default)]
struct TypeIds {
    table: TypeTable,
    /// The ids of a node's parts, while the node is being looked up.
    stack: Vec<u32>,
    /// `Basics.Int`, which is what a `number` variable counts as.
    int: Option<u32>,
    /// What a type node came to, by its address. Only for nodes inside an
    /// allocation that `pins` keeps alive: an address means nothing once
    /// its allocation has been freed and handed out again.
    seen: FxHashMap<usize, Option<u32>>,
    /// The same for an applied type, by the address of its argument list —
    /// together with the type's name, since nothing says two types cannot
    /// share one list.
    apps: FxHashMap<usize, (Name, Name, Option<u32>)>,
    /// And for a whole record, by the address of its field list.
    rows: FxHashMap<usize, Option<u32>>,
    pinned: FxHashSet<usize>,
    pins: Vec<TypePin>,
    /// Whether an allocation — a boxed type, an argument list, a field list —
    /// has no variable of any kind in it, by its address. See `subst_shared`.
    ground: FxHashMap<usize, bool>,
    /// Between `FreshTypeIds::new` and its drop. Outside that nothing is
    /// remembered by address, because nothing would ever let go of it.
    active: bool,
}

/// The types themselves, each once, numbered in the order they were met.
#[derive(Default)]
struct TypeTable {
    /// The latest id whose node hashes to this (`NodeRef::hash`); `next`
    /// leads from an id to the one before it with the same hash. A table
    /// keyed by the node would want an owned node to ask with, and asking is
    /// nearly all that ever happens: a type is met thousands of times and is
    /// new once.
    index: FxHashMap<u64, u32>,
    next: Vec<Option<u32>>,
    nodes: Vec<TypeNode>,
    /// What each id is written as: the type spelled out as `write_mangled`
    /// has it when that is short — most names stay readable in a dump, and a
    /// short spelling is no slower than a number — and `#id` (`None`) when
    /// not.
    texts: Vec<Option<Box<str>>>,
    /// `type_depth` of each, and how many nodes it has written out in full
    /// (`type_exceeds_nodes`): both asked of every specialization.
    depth: Vec<u32>,
    size: Vec<u64>,
}

enum TypeNode {
    App(Name, Name, Box<[u32]>),
    Fn(u32, u32),
    Tup(u32, u32, Option<u32>),
    /// In field-name order.
    Rec(Box<[(Name, u32)]>),
    Unit,
    /// A `comparable`, `appendable` or `compappend` variable.
    Class(&'static str),
}

/// A `TypeNode` to look up, borrowed from wherever its parts are.
#[derive(Clone, Copy)]
enum NodeRef<'a> {
    App(&'a Name, &'a Name, &'a [u32]),
    Fn(u32, u32),
    Tup(u32, u32, Option<u32>),
    Rec(&'a [(Name, u32)]),
    Unit,
    Class(&'static str),
}

impl NodeRef<'_> {
    fn hash(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = crate::data::fxhash::FxHasher::default();
        match self {
            NodeRef::App(home, name, args) => {
                0u8.hash(&mut h);
                home.as_str().hash(&mut h);
                name.as_str().hash(&mut h);
                args.hash(&mut h);
            }
            NodeRef::Fn(a, b) => {
                1u8.hash(&mut h);
                a.hash(&mut h);
                b.hash(&mut h);
            }
            NodeRef::Tup(a, b, c) => {
                2u8.hash(&mut h);
                a.hash(&mut h);
                b.hash(&mut h);
                c.hash(&mut h);
            }
            NodeRef::Rec(fields) => {
                3u8.hash(&mut h);
                for (name, id) in fields.iter() {
                    name.as_str().hash(&mut h);
                    id.hash(&mut h);
                }
            }
            NodeRef::Unit => 4u8.hash(&mut h),
            NodeRef::Class(class) => {
                5u8.hash(&mut h);
                class.hash(&mut h);
            }
        }
        h.finish()
    }

    fn is(&self, node: &TypeNode) -> bool {
        match (self, node) {
            (NodeRef::App(home, name, args), TypeNode::App(home2, name2, args2)) => {
                **args == **args2 && *name == name2 && *home == home2
            }
            (NodeRef::Fn(a, b), TypeNode::Fn(a2, b2)) => a == a2 && b == b2,
            (NodeRef::Tup(a, b, c), TypeNode::Tup(a2, b2, c2)) => a == a2 && b == b2 && c == c2,
            (NodeRef::Rec(fields), TypeNode::Rec(fields2)) => **fields == **fields2,
            (NodeRef::Unit, TypeNode::Unit) => true,
            (NodeRef::Class(class), TypeNode::Class(class2)) => class == class2,
            _ => false,
        }
    }

    fn owned(&self) -> TypeNode {
        match *self {
            NodeRef::App(home, name, args) => TypeNode::App(home.clone(), name.clone(), args.into()),
            NodeRef::Fn(a, b) => TypeNode::Fn(a, b),
            NodeRef::Tup(a, b, c) => TypeNode::Tup(a, b, c),
            NodeRef::Rec(fields) => TypeNode::Rec(fields.into()),
            NodeRef::Unit => TypeNode::Unit,
            NodeRef::Class(class) => TypeNode::Class(class),
        }
    }

    fn each_part(&self, mut each: impl FnMut(u32)) {
        match *self {
            NodeRef::App(_, _, args) => args.iter().for_each(|&id| each(id)),
            NodeRef::Fn(a, b) => {
                each(a);
                each(b);
            }
            NodeRef::Tup(a, b, c) => {
                each(a);
                each(b);
                if let Some(c) = c {
                    each(c);
                }
            }
            NodeRef::Rec(fields) => fields.iter().for_each(|&(_, id)| each(id)),
            NodeRef::Unit | NodeRef::Class(_) => {}
        }
    }
}

impl TypeTable {
    /// A spelling longer than this is replaced by a number.
    const SHORT: usize = 80;

    fn intern(&mut self, node: NodeRef) -> u32 {
        let hash = node.hash();
        let latest = self.index.get(&hash).copied();
        let mut at = latest;
        while let Some(id) = at {
            if node.is(&self.nodes[id as usize]) {
                return id;
            }
            at = self.next[id as usize];
        }
        let id = self.nodes.len() as u32;
        let (mut depth, mut size) = (0u32, 1u64);
        node.each_part(|part| {
            depth = depth.max(self.depth[part as usize]);
            size = size.saturating_add(self.size[part as usize]);
        });
        self.depth.push(depth + 1);
        self.size.push(size);
        let text = self.spelling(&node);
        self.texts.push(text);
        self.nodes.push(node.owned());
        self.next.push(latest);
        self.index.insert(hash, id);
        id
    }

    /// `node` as `write_mangled` spells it, if that is short.
    fn spelling(&self, node: &NodeRef) -> Option<Box<str>> {
        let mut out = String::new();
        let texts = &self.texts;
        let child = |id: &u32, out: &mut String| -> Option<()> {
            out.push_str(texts[*id as usize].as_deref()?);
            (out.len() <= Self::SHORT).then_some(())
        };
        match node {
            NodeRef::App(home, name, args) => {
                let _ = write!(out, "{home}${name}${}", args.len());
                for arg in args.iter() {
                    out.push('$');
                    child(arg, &mut out)?;
                }
            }
            NodeRef::Fn(a, b) => {
                out.push_str("Fn$");
                child(a, &mut out)?;
                out.push('$');
                child(b, &mut out)?;
            }
            NodeRef::Tup(a, b, c) => {
                let _ = write!(out, "Tup{}$", if c.is_some() { 3 } else { 2 });
                child(a, &mut out)?;
                out.push('$');
                child(b, &mut out)?;
                if let Some(c) = c {
                    out.push('$');
                    child(c, &mut out)?;
                }
            }
            NodeRef::Rec(fields) => {
                let _ = write!(out, "Rec{}$", fields.len());
                for (i, (name, id)) in fields.iter().enumerate() {
                    if i > 0 {
                        out.push('$');
                    }
                    let _ = write!(out, "{name}$");
                    child(id, &mut out)?;
                }
            }
            NodeRef::Unit => out.push_str("Unit"),
            NodeRef::Class(class) => {
                out.push('v');
                out.push_str(class);
            }
        }
        (out.len() <= Self::SHORT).then(|| out.into_boxed_str())
    }

    fn write(&self, id: u32, out: &mut String) {
        match &self.texts[id as usize] {
            Some(text) => out.push_str(text),
            None => {
                let _ = write!(out, "#{id}");
            }
        }
    }
}

#[allow(dead_code)]
enum TypePin {
    One(Rc<can::Type>),
    Args(Rc<Vec<can::Type>>),
    Fields(Rc<Vec<(Name, can::Type)>>),
}

impl TypeIds {
    /// The id of `tipe`, or `None` if it has a free variable in it. `tipe`
    /// itself may live anywhere; everything below it is behind an `Rc`.
    fn id_of(&mut self, tipe: &can::Type) -> Option<u32> {
        use can::Type::*;
        let node = match tipe {
            Var(n) => match CONSTRAINT_PREFIXES.iter().find(|c| n.as_str().starts_with(**c)) {
                Some(&"number") => {
                    if self.int.is_none() {
                        let (home, name) = (Name::from("Basics"), Name::from("Int"));
                        self.int = Some(self.table.intern(NodeRef::App(&home, &name, &[])));
                    }
                    return self.int;
                }
                Some(class) => NodeRef::Class(class),
                None => return None,
            },
            Unit => NodeRef::Unit,
            Lambda(a, b) => {
                let a = self.id_of_shared(a)?;
                NodeRef::Fn(a, self.id_of_shared(b)?)
            }
            Type(home, name, args) if args.is_empty() => NodeRef::App(home, name, &[]),
            Type(home, name, args) if Rc::strong_count(args) == 1 => {
                // Nobody else has this list: it was put together a moment
                // ago, for this type, and most likely goes with it. Keeping
                // it alive to remember it by would cost more than looking
                // through it again if it does come back.
                let base = self.stack.len();
                let mut closed = true;
                for arg in args.iter() {
                    match self.id_of(arg) {
                        Some(id) => self.stack.push(id),
                        None => {
                            closed = false;
                            break;
                        }
                    }
                }
                let id = if closed {
                    Some(self.table.intern(NodeRef::App(home, name, &self.stack[base..])))
                } else {
                    None
                };
                self.stack.truncate(base);
                return id;
            }
            Type(home, name, args) => {
                let list = Rc::as_ptr(args) as usize;
                let met = match self.apps.get(&list) {
                    Some((home2, name2, id)) if name2 == name && home2 == home => return *id,
                    known => known.is_some(),
                };
                self.pin(list, || TypePin::Args(args.clone()));
                let base = self.stack.len();
                let mut closed = true;
                for arg in args.iter() {
                    match self.id_of_pinned(arg) {
                        Some(id) => self.stack.push(id),
                        None => {
                            closed = false;
                            break;
                        }
                    }
                }
                let id = if closed {
                    Some(self.table.intern(NodeRef::App(home, name, &self.stack[base..])))
                } else {
                    None
                };
                self.stack.truncate(base);
                if !met {
                    self.apps.insert(list, (home.clone(), name.clone(), id));
                }
                return id;
            }
            Record(fields, _) => {
                let row = Rc::as_ptr(fields) as usize;
                if let Some(known) = self.rows.get(&row) {
                    return *known;
                }
                self.pin(row, || TypePin::Fields(fields.clone()));
                let mut sorted: Vec<(Name, u32)> = Vec::with_capacity(fields.len());
                let mut closed = true;
                for (name, field) in fields.iter() {
                    match self.id_of_pinned(field) {
                        Some(id) => sorted.push((name.clone(), id)),
                        None => {
                            closed = false;
                            break;
                        }
                    }
                }
                let id = closed.then(|| {
                    sorted.sort_by(|a, b| a.0.cmp(&b.0));
                    self.table.intern(NodeRef::Rec(&sorted))
                });
                self.rows.insert(row, id);
                return id;
            }
            Tuple(a, b, c) => {
                let a = self.id_of_shared(a)?;
                let b = self.id_of_shared(b)?;
                let c = match c {
                    Some(c) => Some(self.id_of_shared(c)?),
                    None => None,
                };
                NodeRef::Tup(a, b, c)
            }
        };
        Some(self.table.intern(node))
    }

    /// `type_depth` of `tipe` and its size as `type_exceeds_nodes` counts
    /// it, if it has no free variable.
    fn measure(&mut self, tipe: &can::Type) -> Option<(usize, u64)> {
        let id = self.id_of(tipe)? as usize;
        Some((self.table.depth[id] as usize, self.table.size[id]))
    }

    /// As `id_of`, for a type behind its own `Rc`.
    fn id_of_shared(&mut self, tipe: &Rc<can::Type>) -> Option<u32> {
        if Rc::strong_count(tipe) == 1 {
            // As for an argument list nobody else has: see `id_of`.
            return self.id_of(tipe);
        }
        let address = Rc::as_ptr(tipe) as usize;
        if let Some(known) = self.seen.get(&address) {
            return *known;
        }
        // Pinned exactly when first looked at, so `seen` is the record of
        // that as well: no second set to keep in step with it.
        self.pins.push(TypePin::One(tipe.clone()));
        let id = self.id_of(tipe);
        self.seen.insert(address, id);
        id
    }

    /// As `id_of`, for a node inside an allocation that is already pinned,
    /// whose answer can therefore be kept by address.
    fn id_of_pinned(&mut self, tipe: &can::Type) -> Option<u32> {
        let address = tipe as *const can::Type as usize;
        if let Some(known) = self.seen.get(&address) {
            return *known;
        }
        let id = self.id_of(tipe);
        self.seen.insert(address, id);
        id
    }

    fn pin(&mut self, address: usize, pin: impl FnOnce() -> TypePin) {
        if self.pinned.insert(address) {
            self.pins.push(pin());
        }
    }

    /// Whether `tipe` has no variable in it, of any kind.
    fn is_ground(&mut self, tipe: &can::Type) -> bool {
        use can::Type::*;
        match tipe {
            Var(_) => false,
            Unit => true,
            Lambda(a, b) => self.is_ground_one(a) && self.is_ground_one(b),
            Type(_, _, args) => args.is_empty() || self.is_ground_args(args),
            Record(fields, ext) => ext.is_none() && self.is_ground_fields(fields),
            Tuple(a, b, c) => {
                self.is_ground_one(a)
                    && self.is_ground_one(b)
                    && c.as_ref().is_none_or(|c| self.is_ground_one(c))
            }
        }
    }

    fn is_ground_one(&mut self, tipe: &Rc<can::Type>) -> bool {
        let address = Rc::as_ptr(tipe) as usize;
        if let Some(&known) = self.ground.get(&address) {
            return known;
        }
        self.pins.push(TypePin::One(tipe.clone()));
        let ground = self.is_ground(tipe);
        self.ground.insert(address, ground);
        ground
    }

    fn is_ground_args(&mut self, args: &Rc<Vec<can::Type>>) -> bool {
        let address = Rc::as_ptr(args) as usize;
        if let Some(&known) = self.ground.get(&address) {
            return known;
        }
        self.pin(address, || TypePin::Args(args.clone()));
        let ground = args.iter().all(|arg| self.is_ground(arg));
        self.ground.insert(address, ground);
        ground
    }

    fn is_ground_fields(&mut self, fields: &Rc<Vec<(Name, can::Type)>>) -> bool {
        let address = Rc::as_ptr(fields) as usize;
        if let Some(&known) = self.ground.get(&address) {
            return known;
        }
        self.pin(address, || TypePin::Fields(fields.clone()));
        let ground = fields.iter().all(|(_, field)| self.is_ground(field));
        self.ground.insert(address, ground);
        ground
    }
}

/// Append `tipe`'s mangling to `out`, renaming type variables as it goes.
///
/// This was two passes — `alpha_normalize` building a fully renamed COPY of the
/// type, then `mangle_type` building a `String` per node and joining them into
/// ever-larger `String`s. Mangling runs on every reference at every
/// instantiation, so that allocation churn was most of monomorphization's time
/// on a real application. Fusing them is only possible in one direction:
/// `vars`, the first-occurrence variable numbering, has to thread through the
/// same walk that writes the output.
///
/// **The encoding must be INJECTIVE.** A collision silently merges two
/// specializations of different layouts, which is a miscompile, and each rule
/// below is here because one did:
///
/// - Every VARIABLE-ARITY form carries its child COUNT (`Fn` needs none —
///   `Lambda` is fixed arity 2), making this prefix-unambiguous Polish
///   notation. Without counts the flat `$` joining cannot tell nesting from
///   siblings: `Rec$a_T$b_U` followed by a sibling `$c_V` is byte-identical to
///   a `Rec` whose LAST FIELD contains `c_V` nested one level deeper. Two
///   different types (html-table's `{colA,id,items:List {colB,id,things:…}}`
///   against the same fields with `things` hoisted out) collided to one
///   specialization, and callers handed it rows of the other layout.
/// - Types are qualified by module. Two modules can each declare a `Msg` whose
///   layouts differ — an enum `i32` in one, a tagged pointer in another — and
///   keyed by the short name alone their specializations collided to one
///   symbol.
/// - A field name and its type are separate `$` tokens: `_` is legal in field
///   and variable names, so the old `name_type` form made `{f : oo_vx}` and
///   `{f_voo : x}` collide.
///
/// Renaming variables to `p0, p1, …` is what makes two instantiations differing
/// only in variable NAMES (`Deque (Buffer a17)` against `Deque (Buffer a18)` —
/// inference mints fresh names per use) one specialization. Without it the
/// fixpoint enqueued unboundedly many name-distinct copies, and elm-deque's
/// polymorphic recursion compiled forever at ever-deeper types.
fn write_mangled(tipe: &can::Type, vars: &mut Vec<Name>, out: &mut String) {
    use can::Type::*;
    match tipe {
        Var(n) => {
            // A constrained variable mangles by its class, not its spelling, so
            // `number` stays meaningful; an unconstrained `number` defaults to
            // Int exactly as elm does at the end of inference and as `layout_of`
            // treats it. Without that, a concrete call site (`Int`) and a
            // definition discovered with the variable still unresolved
            // (`number`) mangle differently for identical code, and the call
            // finds no target.
            match CONSTRAINT_PREFIXES.iter().find(|c| n.as_str().starts_with(**c)) {
                Some(&"number") => out.push_str("Basics$Int$0"),
                Some(class) => {
                    out.push('v');
                    out.push_str(class);
                }
                None => {
                    let index = match vars.iter().position(|v| v == n) {
                        Some(i) => i,
                        None => {
                            vars.push(n.clone());
                            vars.len() - 1
                        }
                    };
                    let _ = write!(out, "vp{index}");
                }
            }
        }
        Type(home, name, args) if args.is_empty() => {
            let _ = write!(out, "{home}${name}$0");
        }
        Type(home, name, args) => {
            let _ = write!(out, "{home}${name}${}", args.len());
            for arg in args.iter() {
                out.push('$');
                write_mangled(arg, vars, out);
            }
        }
        Lambda(a, b) => {
            out.push_str("Fn$");
            write_mangled(a, vars, out);
            out.push('$');
            write_mangled(b, vars, out);
        }
        Tuple(a, b, c) => {
            let _ = write!(out, "Tup{}$", if c.is_some() { 3 } else { 2 });
            write_mangled(a, vars, out);
            out.push('$');
            write_mangled(b, vars, out);
            if let Some(c) = c {
                out.push('$');
                write_mangled(c, vars, out);
            }
        }
        Record(fields, _) => {
            // Sorted by field name (unique per record). Field order is not
            // canonical in node types — row-variable expansion appends
            // extension fields after the named ones, while fully-inferred nodes
            // carry them sorted — but the layout sorts by name, so this must
            // too or one record type mangles to two names and a reference
            // resolves to a missing sibling copy. Sorting also keeps the
            // variable numbering above canonical: numbering by raw traversal
            // order made two alpha-EQUAL records number their variables
            // differently, so they mangled apart and a use resolved to a
            // specialization created under the other name (the elm-charts
            // `stack$…vp0…vp1…` against `…vp1…vp0…` unbound-local bug).
            let mut sorted: Vec<&(Name, can::Type)> = fields.iter().collect();
            sorted.sort_by(|a, b| a.0.cmp(&b.0));
            // `Rec{n}$` — the separator is written even for an empty record,
            // which is what the `format!`/`join` pair this replaces produced.
            let _ = write!(out, "Rec{}$", sorted.len());
            for (i, (name, ty)) in sorted.into_iter().enumerate() {
                if i > 0 {
                    out.push('$');
                }
                let _ = write!(out, "{name}$");
                write_mangled(ty, vars, out);
            }
        }
        Unit => out.push_str("Unit"),
    }
}

/// Apply a substitution to a type, replacing bound variables.
///
/// Sharing-preserving: a subtree that no substitution touches is returned
/// UNCHANGED (an O(1) `Rc` clone), not rebuilt. This is essential after
/// interning — `spec.expr` calls this per body node, and a naive rebuild would
/// re-materialize a large shared type (elm-athlete's style records) on every
/// call, re-inflating the very duplication interning removes. `subst_shared`
/// returns `None` for "unchanged" so callers can reuse the original `Rc`.
fn apply_subst(subst: &FxHashMap<Name, can::Type>, tipe: &can::Type) -> can::Type {
    subst_shared(subst, tipe).unwrap_or_else(|| tipe.clone())
}

/// The substitution workhorse. Returns `None` when `tipe` is unchanged (nothing
/// in it was substituted), letting the caller keep the shared original.
///
/// A specialization applies its substitution to the type of every node in
/// its body, and most of those types have no variable in them at all: the
/// `model` being passed around is the same three-hundred-node record at every
/// mention. Walking each one to find nothing to replace was most of
/// monomorphization, so whether an allocation holds a variable is remembered
/// by its address (`TypeIds::ground`) and asked before going in.
fn subst_shared(subst: &FxHashMap<Name, can::Type>, tipe: &can::Type) -> Option<can::Type> {
    subst_walk(subst, tipe, false)
}

/// `subst_shared`, where `numbers` says that a `number` variable the
/// substitution has nothing for is an Int: so for the type of a node, where
/// such a variable is one nothing settled, and not for the type of a local
/// definition, where it is one each use settles for itself.
fn subst_walk(subst: &FxHashMap<Name, can::Type>, tipe: &can::Type, numbers: bool) -> Option<can::Type> {
    use can::Type::*;
    if subst.is_empty() && !numbers {
        return None;
    }
    // Nothing to ask about a leaf, and the asking is not free.
    let ground = match tipe {
        Var(_) => false,
        Unit => true,
        Type(_, _, args) if args.is_empty() => true,
        _ => TYPE_IDS.with(|ids| {
            let mut ids = ids.borrow_mut();
            ids.active && ids.is_ground(tipe)
        }),
    };
    if ground {
        return None;
    }
    // An unchanged child: reuse the shared `Rc` (O(1)); a changed one: box the
    // new type. `changed` tracks whether any child actually differed.
    fn child(subst: &FxHashMap<Name, can::Type>, rc: &Rc<can::Type>, changed: &mut bool, numbers: bool) -> Rc<can::Type> {
        match subst_walk(subst, rc, numbers) {
            Some(t) => {
                *changed = true;
                Rc::new(t)
            }
            None => rc.clone(),
        }
    }
    match tipe {
        Var(name) => subst.get(name).cloned().or_else(|| {
            (numbers && name.as_str().starts_with("number"))
                .then(|| Type(Name::from("Basics"), Name::from("Int"), Rc::new(Vec::new())))
        }),
        Unit => None,
        Lambda(a, b) => {
            let mut changed = false;
            let na = child(subst, a, &mut changed, numbers);
            let nb = child(subst, b, &mut changed, numbers);
            changed.then(|| Lambda(na, nb))
        }
        Tuple(a, b, c) => {
            let mut changed = false;
            let na = child(subst, a, &mut changed, numbers);
            let nb = child(subst, b, &mut changed, numbers);
            let nc = c.as_ref().map(|c| child(subst, c, &mut changed, numbers));
            changed.then(|| Tuple(na, nb, nc))
        }
        Type(home, name, args) => {
            let mut changed = false;
            let new: Vec<can::Type> = args
                .iter()
                .map(|a| match subst_walk(subst, a, numbers) {
                    Some(t) => {
                        changed = true;
                        t
                    }
                    None => a.clone(),
                })
                .collect();
            changed.then(|| Type(home.clone(), name.clone(), Rc::new(new)))
        }
        Record(fields, ext) => {
            let mut changed = false;
            let mut new_fields: Vec<(Name, can::Type)> = fields
                .iter()
                .map(|(n, t)| match subst_walk(subst, t, numbers) {
                    Some(t) => {
                        changed = true;
                        (n.clone(), t)
                    }
                    None => (n.clone(), t.clone()),
                })
                .collect();
            // Expand a bound row variable into the record's remaining fields, so
            // a specialized open record becomes the full closed record its
            // concrete layout requires.
            let mut new_ext = ext.clone();
            if let Some(x) = ext {
                if let Some(Record(extra, extra_ext)) = subst.get(x) {
                    changed = true;
                    let present: FxHashSet<&Name> =
                        new_fields.iter().map(|(n, _)| n).collect();
                    let extra: Vec<(Name, can::Type)> = extra
                        .iter()
                        .filter(|(n, _)| !present.contains(n))
                        .map(|(n, t)| (n.clone(), apply_subst(subst, t)))
                        .collect();
                    new_fields.extend(extra);
                    new_ext = extra_ext.clone();
                }
            }
            changed.then(|| Record(Rc::new(new_fields), new_ext))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::mangle;
    use crate::ast::canonical as can;
    use crate::data::Name;

    fn user_type(module: &str, name: &str) -> can::Type {
        can::Type::Type(Name::from(module), Name::from(name), std::rc::Rc::new(Vec::new()))
    }

    #[test]
    fn mangle_qualifies_type_by_module() {
        // Two modules can each declare a same-named type (`Msg`) with different
        // layouts. Keyed by the short name alone their specializations collided
        // to one symbol — invalid IR or a silent miscompile. The mangled type
        // must include the module so they stay distinct.
        let a = mangle(
            &Name::from("Test.Html.Event"),
            &Name::from("expect"),
            &user_type("Bootstrap.ButtonTest", "Msg"),
        );
        let b = mangle(
            &Name::from("Test.Html.Event"),
            &Name::from("expect"),
            &user_type("Bootstrap.AlertTest", "Msg"),
        );
        assert_ne!(a, b);
        assert!(a.as_str().contains("Bootstrap.ButtonTest$Msg"));
    }

    #[test]
    fn mangle_number_default_matches_concrete_int() {
        // A call site with a concrete `Int` and a definition still carrying an
        // unresolved `number` must mangle identically, or the call finds no
        // target.
        let concrete = mangle(
            &Name::from("M"),
            &Name::from("f"),
            &can::Type::Type(Name::from("Basics"), Name::from("Int"), std::rc::Rc::new(Vec::new())),
        );
        let defaulted = mangle(
            &Name::from("M"),
            &Name::from("f"),
            &can::Type::Var(Name::from("number")),
        );
        assert_eq!(concrete, defaulted);
    }
}
