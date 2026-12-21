//! Port of `Type.Type`, `Type.UnionFind`, and `Type.Unify`.
//!
//! Types under inference live in a union-find pool of `Descriptor`s.
//! Unification merges equivalence classes and enforces Elm's special
//! `number` / `comparable` / `appendable` pseudo-typeclasses.

use std::collections::BTreeMap;
use std::rc::Rc;

use crate::ast::canonical as can;
use crate::data::fxhash::{FxHashMap, FxHashSet};
use crate::data::Name;
use crate::reporting::type_error::{ErrorType, Extension, Super as ErrorSuper};

pub type Variable = usize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Super {
    Number,
    Comparable,
    Appendable,
    CompAppend,
}

impl Super {
    pub fn name(self) -> &'static str {
        match self {
            Super::Number => "number",
            Super::Comparable => "comparable",
            Super::Appendable => "appendable",
            Super::CompAppend => "compappend",
        }
    }
}

#[derive(Debug, Clone)]
pub enum Content {
    FlexVar(Option<Name>),
    FlexSuper(Super, Option<Name>),
    RigidVar(Name),
    RigidSuper(Super, Name),
    Structure(FlatType),
    /// A type with no variables in it, not yet spelled out: see
    /// `ClosedTypes`. `Pool::content` never returns this — it spells the type
    /// out one level first — so only code that reads a descriptor in place
    /// ever meets it.
    Closed(ClosedId),
    /// Absorbs everything after an error has been reported, preventing
    /// error cascades.
    Error,
}

/// Names one variable-free type in a `ClosedTypes` table.
pub type ClosedId = u32;

/// The variable-free types a module mentions, each stored once.
///
/// Most of what a checker is asked about has no variables in it: `Int`,
/// `String`, and above all the application's own records, which an annotation
/// names by alias and which arrive here already expanded. Instantiating
/// `update : Msg -> Model -> ( Model, Cmd Msg )` used to copy every field of
/// `Model`, recursively, into fresh variables — once per use — and unifying two
/// such copies walked both, field by field, to learn that `Model` is `Model`.
/// On a real application that was most of type checking.
///
/// So a variable-free type becomes one variable holding `Content::Closed(id)`.
/// Two of those unify by comparing ids, because a type with no variables
/// unifies with another exactly when they are the same type, and each type has
/// one id. Meeting anything else — a record access, a pattern — spells it out
/// one level (`Pool::spell_out`), its children closed in turn, after which it
/// is an ordinary structure. Every use still gets a variable of its own, which
/// matters: a variable marked `Error` after a mismatch must absorb later
/// problems with *that* expression, not with every `Int` in the module.
#[derive(Default)]
pub struct ClosedTypes {
    nodes: Vec<ClosedNode>,
    /// Each node as a type, exactly as `variable_to_type` would rebuild it
    /// from the spelled-out structure (record fields in name order).
    types: Vec<can::Type>,
    index: FxHashMap<ClosedNode, ClosedId>,
    /// What a type node came to, by its address. Schemes are instantiated
    /// over and over and share subtrees through `Rc`, so this is what makes
    /// the second visit to a type constant work. An address means nothing
    /// once its allocation is gone, so only nodes inside a pinned allocation
    /// are recorded.
    seen: FxHashMap<usize, Option<ClosedId>>,
    /// The same for a whole closed record, by the address of its field list:
    /// an alias for a record is expanded once and shared, so this is what
    /// makes the hundredth mention of `Model` one lookup instead of one per
    /// field.
    rows: FxHashMap<usize, Option<ClosedId>>,
    pinned: FxHashSet<usize>,
    pins: Vec<Pin>,
}

#[derive(PartialEq, Eq, Hash)]
enum ClosedNode {
    App(Name, Name, Box<[ClosedId]>),
    Fun(ClosedId, ClosedId),
    /// In field-name order, one entry per name.
    Record(Box<[(Name, ClosedId)]>),
    Unit,
    Tuple(ClosedId, ClosedId, Option<ClosedId>),
}

/// Keeps an allocation alive so the addresses inside it stay meaningful.
#[allow(dead_code)]
enum Pin {
    One(Rc<can::Type>),
    Args(Rc<Vec<can::Type>>),
    Fields(Rc<Vec<(Name, can::Type)>>),
}

impl ClosedTypes {
    /// The id of `tipe` if it has no variables in it. `tipe` itself may live
    /// anywhere; everything below it is reached through an `Rc`, which is
    /// pinned.
    pub fn id_of(&mut self, tipe: &can::Type) -> Option<ClosedId> {
        let node = match tipe {
            can::Type::Var(_) => return None,
            can::Type::Unit => ClosedNode::Unit,
            can::Type::Lambda(arg, result) => {
                let arg = self.id_of_shared(arg);
                let result = self.id_of_shared(result);
                ClosedNode::Fun(arg?, result?)
            }
            can::Type::Type(home, name, args) => {
                if args.is_empty() {
                    ClosedNode::App(home.clone(), name.clone(), Box::new([]))
                } else {
                    self.pin(Rc::as_ptr(args) as usize, || Pin::Args(args.clone()));
                    let mut ids = Vec::with_capacity(args.len());
                    let mut closed = true;
                    for arg in args.iter() {
                        match self.id_of_pinned(arg) {
                            Some(id) => ids.push(id),
                            None => closed = false,
                        }
                    }
                    if !closed {
                        return None;
                    }
                    ClosedNode::App(home.clone(), name.clone(), ids.into_boxed_slice())
                }
            }
            can::Type::Record(fields, extension) => {
                let row = Rc::as_ptr(fields) as usize;
                if extension.is_none() {
                    if let Some(known) = self.rows.get(&row) {
                        return *known;
                    }
                }
                self.pin(row, || Pin::Fields(fields.clone()));
                let mut ids = Vec::with_capacity(fields.len());
                let mut closed = extension.is_none();
                for (name, field) in fields.iter() {
                    match self.id_of_pinned(field) {
                        Some(id) => ids.push((name.clone(), id)),
                        None => closed = false,
                    }
                }
                if !closed {
                    if extension.is_none() {
                        self.rows.insert(row, None);
                    }
                    return None;
                }
                // The order a row keeps its fields in, and — should a name
                // somehow repeat — the later one winning, as inserting them
                // into a row one by one has it.
                if !ids.windows(2).all(|pair| pair[0].0 < pair[1].0) {
                    ids.sort_by(|a, b| a.0.cmp(&b.0));
                    let mut kept: Vec<(Name, ClosedId)> = Vec::with_capacity(ids.len());
                    for field in ids {
                        match kept.last_mut() {
                            Some(last) if last.0 == field.0 => *last = field,
                            _ => kept.push(field),
                        }
                    }
                    ids = kept;
                }
                let id = self.intern(ClosedNode::Record(ids.into_boxed_slice()));
                self.rows.insert(row, Some(id));
                return Some(id);
            }
            can::Type::Tuple(a, b, c) => {
                let a = self.id_of_shared(a);
                let b = self.id_of_shared(b);
                let c = match c {
                    Some(c) => Some(self.id_of_shared(c)?),
                    None => None,
                };
                ClosedNode::Tuple(a?, b?, c)
            }
        };
        Some(self.intern(node))
    }

    /// As `id_of`, for a type behind its own `Rc`.
    fn id_of_shared(&mut self, tipe: &Rc<can::Type>) -> Option<ClosedId> {
        self.pin(Rc::as_ptr(tipe) as usize, || Pin::One(tipe.clone()));
        self.id_of_pinned(tipe)
    }

    /// As `id_of`, for a node inside an allocation that is already pinned,
    /// whose answer can therefore be kept by address.
    pub fn id_of_pinned(&mut self, tipe: &can::Type) -> Option<ClosedId> {
        let address = tipe as *const can::Type as usize;
        if let Some(known) = self.seen.get(&address) {
            return *known;
        }
        let id = self.id_of(tipe);
        self.seen.insert(address, id);
        id
    }

    fn pin(&mut self, address: usize, pin: impl FnOnce() -> Pin) {
        if self.pinned.insert(address) {
            self.pins.push(pin());
        }
    }

    fn intern(&mut self, node: ClosedNode) -> ClosedId {
        if let Some(id) = self.index.get(&node) {
            return *id;
        }
        let at = |id: &ClosedId| self.types[*id as usize].clone();
        let tipe = match &node {
            ClosedNode::App(home, name, args) => {
                can::Type::Type(home.clone(), name.clone(), Rc::new(args.iter().map(at).collect()))
            }
            ClosedNode::Fun(arg, result) => can::Type::Lambda(Rc::new(at(arg)), Rc::new(at(result))),
            ClosedNode::Record(fields) => can::Type::Record(
                Rc::new(fields.iter().map(|(name, id)| (name.clone(), at(id))).collect()),
                None,
            ),
            ClosedNode::Unit => can::Type::Unit,
            ClosedNode::Tuple(a, b, c) => {
                can::Type::Tuple(Rc::new(at(a)), Rc::new(at(b)), c.as_ref().map(|c| Rc::new(at(c))))
            }
        };
        let id = self.nodes.len() as ClosedId;
        self.types.push(tipe);
        self.nodes.push(ClosedNode::clone_of(&node));
        self.index.insert(node, id);
        id
    }

    pub fn type_of(&self, id: ClosedId) -> can::Type {
        self.types[id as usize].clone()
    }
}

impl ClosedNode {
    fn clone_of(node: &ClosedNode) -> ClosedNode {
        match node {
            ClosedNode::App(home, name, args) => ClosedNode::App(home.clone(), name.clone(), args.clone()),
            ClosedNode::Fun(arg, result) => ClosedNode::Fun(*arg, *result),
            ClosedNode::Record(fields) => ClosedNode::Record(fields.clone()),
            ClosedNode::Unit => ClosedNode::Unit,
            ClosedNode::Tuple(a, b, c) => ClosedNode::Tuple(*a, *b, *c),
        }
    }
}

/// A record's fields. Shared, so passing a row around is a refcount bump
/// rather than a `BTreeMap` copy; `Rc::make_mut` clones only when a row is
/// actually modified.
pub type Row = std::rc::Rc<BTreeMap<Name, Variable>>;

#[derive(Debug, Clone)]
pub enum FlatType {
    /// home module, type name, arguments.
    App(Name, Name, Vec<Variable>),
    Fun(Variable, Variable),
    EmptyRecord,
    /// A record row and its extension. The row is shared rather than owned:
    /// copying a `FlatType` is constant work in the checker's hot paths, and
    /// records are what a real Elm codebase is mostly made of.
    Record(Row, Variable),
    Unit,
    Tuple(Variable, Variable, Option<Variable>),
}

struct Descriptor {
    parent: Option<Variable>,
    content: Content,
    /// The closed type this is known to be, once that is no longer written in
    /// `content`: it was spelled out, or it was unified with one. A variable
    /// that has been a closed type is that type for good — unifying can only
    /// succeed against the same type — until an error overwrites it.
    ///
    /// Knowing is worth a lot. Nothing under such a variable is a type
    /// variable, so nobody looking for one has to look inside; and it unifies
    /// with a closed type that has not been spelled out by comparing ids.
    closed: Option<ClosedId>,
}

pub struct Pool {
    descriptors: Vec<Descriptor>,
    pub closed: ClosedTypes,
    /// Scratch for `occurs`, reused across calls. It runs on every binding of
    /// a variable to a structure, and allocating a worklist and a visited set
    /// each time cost more than the walk.
    occurs_stack: Vec<Variable>,
    occurs_seen: crate::data::fxhash::FxHashSet<Variable>,
}

#[derive(Debug, Clone)]
pub struct UnifyError {
    /// Left and right sides rendered for the error message; the caller adds
    /// region and context.
    pub message: String,
}

type Unify = Result<(), UnifyError>;

impl Pool {
    pub fn new(closed: ClosedTypes) -> Pool {
        Pool {
            descriptors: Vec::new(),
            closed,
            occurs_stack: Vec::new(),
            occurs_seen: Default::default(),
        }
    }

    pub fn fresh(&mut self, content: Content) -> Variable {
        self.descriptors.push(Descriptor {
            parent: None,
            content,
            closed: None,
        });
        self.descriptors.len() - 1
    }

    pub fn fresh_var(&mut self) -> Variable {
        self.fresh(Content::FlexVar(None))
    }

    pub fn find(&mut self, var: Variable) -> Variable {
        let mut root = var;
        while let Some(parent) = self.descriptors[root].parent {
            root = parent;
        }
        // Path compression.
        let mut current = var;
        while let Some(parent) = self.descriptors[current].parent {
            self.descriptors[current].parent = Some(root);
            current = parent;
        }
        root
    }

    /// What a variable stands for. A closed type is spelled out one level
    /// first, so the caller sees a structure like any other.
    pub fn content(&mut self, var: Variable) -> Content {
        let root = self.find(var);
        self.spell_out(root);
        self.descriptors[root].content.clone()
    }

    /// The closed type a variable is known to stand for, spelled out or not:
    /// the cheap question to ask before `content`.
    pub fn closed_id(&mut self, var: Variable) -> Option<ClosedId> {
        let root = self.find(var);
        self.closed_at(root)
    }

    fn closed_at(&self, root: Variable) -> Option<ClosedId> {
        match self.descriptors[root].content {
            Content::Closed(id) => Some(id),
            _ => self.descriptors[root].closed,
        }
    }

    /// Turn a closed type into the structure it abbreviates, one level deep:
    /// its children are new variables, closed in turn. This is exactly what
    /// instantiating the type eagerly would have built here, minus everything
    /// below that nobody has looked at yet.
    fn spell_out(&mut self, root: Variable) {
        let Content::Closed(id) = self.descriptors[root].content else {
            return;
        };
        let descriptors = &mut self.descriptors;
        let mut child = |content: Content| {
            descriptors.push(Descriptor { parent: None, content, closed: None });
            descriptors.len() - 1
        };
        let flat = match &self.closed.nodes[id as usize] {
            ClosedNode::App(home, name, args) => FlatType::App(
                home.clone(),
                name.clone(),
                args.iter().map(|arg| child(Content::Closed(*arg))).collect(),
            ),
            ClosedNode::Fun(arg, result) => {
                let arg = child(Content::Closed(*arg));
                FlatType::Fun(arg, child(Content::Closed(*result)))
            }
            ClosedNode::Record(fields) => {
                let row: BTreeMap<Name, Variable> = fields
                    .iter()
                    .map(|(name, field)| (name.clone(), child(Content::Closed(*field))))
                    .collect();
                FlatType::Record(Row::new(row), child(Content::Structure(FlatType::EmptyRecord)))
            }
            ClosedNode::Unit => FlatType::Unit,
            ClosedNode::Tuple(a, b, c) => {
                let a = child(Content::Closed(*a));
                let b = child(Content::Closed(*b));
                FlatType::Tuple(a, b, c.map(|c| child(Content::Closed(c))))
            }
        };
        self.descriptors[root].content = Content::Structure(flat);
        self.descriptors[root].closed = Some(id);
    }

    pub fn set_content(&mut self, var: Variable, content: Content) {
        let root = self.find(var);
        if matches!(content, Content::Error) {
            self.descriptors[root].closed = None;
        }
        self.descriptors[root].content = content;
    }

    /// The name a type variable carries, if it is one and has one — read in
    /// place, without copying or spelling anything out.
    pub fn variable_name(&mut self, var: Variable) -> Option<Name> {
        let root = self.find(var);
        match &self.descriptors[root].content {
            Content::RigidVar(name)
            | Content::FlexVar(Some(name))
            | Content::RigidSuper(_, name) => Some(name.clone()),
            _ => None,
        }
    }

    /// The fields of a record whose shape is already known, with the variable
    /// each one has. `None` for anything that is not (yet) a record.
    pub fn known_row(&mut self, var: Variable) -> Option<Row> {
        let root = self.find(var);
        self.spell_out(root);
        match &self.descriptors[root].content {
            Content::Structure(FlatType::Record(..)) => Some(self.gather_fields(root).0),
            _ => None,
        }
    }

    /// Append `var`'s immediate children to `out` without copying anything.
    ///
    /// The alternative — `content()` then `flat_children()` — clones the whole
    /// structure and allocates a vector for every node visited, which is a lot
    /// when walking a type.
    pub(crate) fn push_children_of(&mut self, var: Variable, out: &mut Vec<Variable>) {
        let root = self.find(var);
        // No type variable is under a closed type, and type variables are all
        // anyone walking a type's children is after.
        if self.descriptors[root].closed.is_some() {
            return;
        }
        if let Content::Structure(flat) = &self.descriptors[root].content {
            push_children(flat, out);
        }
    }

    /// Point `absorbed` at `keep`, leaving `keep`'s content alone.
    ///
    /// This is `merge(keep, absorbed, <keep's own content>)` without the copy.
    /// Whenever the content handed to `merge` is the surviving descriptor's
    /// own, the assignment is a no-op — and for a record that no-op clones the
    /// entire field map.
    fn absorb(&mut self, keep: Variable, absorbed: Variable) {
        let keep_root = self.find(keep);
        let absorbed_root = self.find(absorbed);
        if keep_root != absorbed_root {
            self.descriptors[absorbed_root].parent = Some(keep_root);
            self.learn_closed(keep_root, absorbed_root);
        }
    }

    /// Two variables just became one: if either was known to be a closed
    /// type, the survivor is.
    fn learn_closed(&mut self, keep_root: Variable, absorbed_root: Variable) {
        if self.descriptors[keep_root].closed.is_none() {
            self.descriptors[keep_root].closed = self.closed_at(absorbed_root);
        }
    }

    fn merge(&mut self, a: Variable, b: Variable, content: Content) {
        let a_root = self.find(a);
        let b_root = self.find(b);
        if a_root != b_root {
            self.descriptors[b_root].parent = Some(a_root);
            self.learn_closed(a_root, b_root);
        }
        if matches!(content, Content::Error) {
            self.descriptors[a_root].closed = None;
        }
        self.descriptors[a_root].content = content;
    }

    // UNIFICATION

    pub fn unify(&mut self, a: Variable, b: Variable) -> Unify {
        let a_root = self.find(a);
        let b_root = self.find(b);
        if a_root == b_root {
            return Ok(());
        }
        use Content::*;

        // Settle the common shapes before copying anything. A fresh variable
        // meeting something else is by far the most frequent unification, and
        // in that case the surviving side keeps the content it already has —
        // so there is nothing to copy, only a parent pointer to set. Reading
        // the discriminants by reference keeps a record's field map out of it.
        {
            let a_here = &self.descriptors[a_root].content;
            let b_here = &self.descriptors[b_root].content;
            let error = matches!(a_here, Error) || matches!(b_here, Error);
            let a_flex = matches!(a_here, FlexVar(_));
            let b_flex = matches!(b_here, FlexVar(_));
            if error {
                self.merge(a_root, b_root, Error);
                return Ok(());
            }
            if a_flex {
                self.occurs_guard(a_root, b_root)?;
                self.absorb(b_root, a_root);
                return Ok(());
            }
            if b_flex {
                self.occurs_guard(b_root, a_root)?;
                self.absorb(a_root, b_root);
                return Ok(());
            }
        }

        // Two closed types are the same type exactly when they are the same
        // entry, and unifying a type with itself changes nothing. Any other
        // pairing involving one is settled on the structures: spelled out,
        // two different closed types fail wherever they first differ, as two
        // eager copies of them would have.
        //
        // The same goes when only one side is still unspelled and the other
        // is known to be that type: the unspelled side has no children anyone
        // could be holding, so it simply joins the other. (Two spelled-out
        // sides go the long way, so that their children are joined too.)
        if let (Some(a_id), Some(b_id)) = (self.closed_at(a_root), self.closed_at(b_root)) {
            if a_id == b_id {
                if matches!(self.descriptors[b_root].content, Closed(_)) {
                    self.absorb(a_root, b_root);
                    return Ok(());
                }
                if matches!(self.descriptors[a_root].content, Closed(_)) {
                    self.absorb(b_root, a_root);
                    return Ok(());
                }
            }
        }
        self.spell_out(a_root);
        self.spell_out(b_root);

        // Two structures. Records go through their gathered rows and never
        // look at the structures at all, so nothing is copied for them; the
        // rest need the flats by value, because unifying the children borrows
        // the pool mutably — but one copy each, not the two that going via
        // `Content` and then out of the match again would cost.
        {
            let a_here = &self.descriptors[a_root].content;
            let b_here = &self.descriptors[b_root].content;
            match (a_here, b_here) {
                (
                    Structure(FlatType::Record(..)),
                    Structure(FlatType::Record(..)),
                ) => {
                    let (fields1, ext1) = self.gather_fields(a_root);
                    let (fields2, ext2) = self.gather_fields(b_root);
                    return self.unify_records(a_root, b_root, fields1, ext1, fields2, ext2);
                }
                (Structure(a_flat), Structure(b_flat)) => {
                    let (a_flat, b_flat) = (a_flat.clone(), b_flat.clone());
                    return self.unify_structures(a_root, a_flat, b_root, b_flat);
                }
                _ => {}
            }
        }

        let a_content = self.descriptors[a_root].content.clone();
        let b_content = self.descriptors[b_root].content.clone();
        match (&a_content, &b_content) {
            (Error, _) | (_, Error) => {
                self.merge(a_root, b_root, Error);
                Ok(())
            }
            (FlexVar(_), _) => {
                self.occurs_guard(a_root, b_root)?;
                self.merge(b_root, a_root, b_content);
                Ok(())
            }
            (_, FlexVar(_)) => {
                self.occurs_guard(b_root, a_root)?;
                self.merge(a_root, b_root, a_content);
                Ok(())
            }
            (FlexSuper(a_super, _), FlexSuper(b_super, name)) => {
                match combine_supers(*a_super, *b_super) {
                    Some(combined) => {
                        self.merge(a_root, b_root, FlexSuper(combined, name.clone()));
                        Ok(())
                    }
                    None => Err(self.mismatch(a_root, b_root)),
                }
            }
            (FlexSuper(super_, _), Structure(_)) => {
                self.unify_super_structure(a_root, *super_, b_root)
            }
            (Structure(_), FlexSuper(super_, _)) => {
                self.unify_super_structure(b_root, *super_, a_root)
            }
            (FlexSuper(flex, _), RigidSuper(rigid, _)) if rigid_satisfies(*rigid, *flex) => {
                self.merge(b_root, a_root, b_content);
                Ok(())
            }
            (RigidSuper(rigid, _), FlexSuper(flex, _)) if rigid_satisfies(*rigid, *flex) => {
                self.merge(a_root, b_root, a_content);
                Ok(())
            }
            (RigidVar(_), _)
            | (_, RigidVar(_))
            | (RigidSuper(..), _)
            | (_, RigidSuper(..)) => Err(self.mismatch(a_root, b_root)),
            (Structure(a_flat), Structure(b_flat)) => {
                self.unify_structures(a_root, a_flat.clone(), b_root, b_flat.clone())
            }
            (Closed(_), _) | (_, Closed(_)) => unreachable!("both sides were spelled out above"),
        }
    }

    fn unify_structures(
        &mut self,
        a_root: Variable,
        a_flat: FlatType,
        b_root: Variable,
        b_flat: FlatType,
    ) -> Unify {
        use FlatType::*;
        match (&a_flat, &b_flat) {
            (App(home1, name1, args1), App(home2, name2, args2))
                if home1 == home2 && name1 == name2 && args1.len() == args2.len() =>
            {
                let pairs: Vec<_> = args1.iter().copied().zip(args2.iter().copied()).collect();
                for (x, y) in pairs {
                    self.unify(x, y)?;
                }
                self.merge(a_root, b_root, Content::Structure(a_flat));
                Ok(())
            }
            (Fun(arg1, result1), Fun(arg2, result2)) => {
                let (arg1, result1, arg2, result2) = (*arg1, *result1, *arg2, *result2);
                self.unify(arg1, arg2)?;
                self.unify(result1, result2)?;
                self.merge(a_root, b_root, Content::Structure(a_flat));
                Ok(())
            }
            (EmptyRecord, EmptyRecord) => {
                self.merge(a_root, b_root, Content::Structure(a_flat));
                Ok(())
            }
            (Record(..), Record(..)) => {
                let (fields1, ext1) = self.gather_fields(a_root);
                let (fields2, ext2) = self.gather_fields(b_root);
                self.unify_records(a_root, b_root, fields1, ext1, fields2, ext2)
            }
            (Record(..), EmptyRecord) | (EmptyRecord, Record(..)) => {
                // {} only unifies with a record whose fields can all be
                // pushed into an empty extension — i.e. no fields at all.
                let (rec_root, empty_root) = if matches!(a_flat, Record(..)) {
                    (a_root, b_root)
                } else {
                    (b_root, a_root)
                };
                let (fields, ext) = self.gather_fields(rec_root);
                if fields.is_empty() {
                    self.unify(ext, empty_root)
                } else {
                    Err(self.mismatch(a_root, b_root))
                }
            }
            (Unit, Unit) => {
                self.merge(a_root, b_root, Content::Structure(a_flat));
                Ok(())
            }
            (Tuple(a1, b1, c1), Tuple(a2, b2, c2)) if c1.is_some() == c2.is_some() => {
                let (a1, b1, c1) = (*a1, *b1, *c1);
                let (a2, b2, c2) = (*a2, *b2, *c2);
                self.unify(a1, a2)?;
                self.unify(b1, b2)?;
                if let (Some(c1), Some(c2)) = (c1, c2) {
                    self.unify(c1, c2)?;
                }
                self.merge(a_root, b_root, Content::Structure(a_flat));
                Ok(())
            }
            _ => Err(self.mismatch(a_root, b_root)),
        }
    }

    /// Collect all fields reachable through nested record extensions,
    /// returning them with the final (non-record) extension variable.
    pub(crate) fn gather_fields(&mut self, var: Variable) -> (Row, Variable) {
        let root = self.find(var);
        self.spell_out(root);
        let Content::Structure(FlatType::Record(row, ext)) = &self.descriptors[root].content
        else {
            return (Row::default(), var);
        };
        let (row, ext) = (row.clone(), *ext);

        // Almost always the extension is not itself a record, and then the row
        // in hand *is* the answer — sharing it costs a refcount bump where
        // rebuilding it costs a whole `BTreeMap`.
        let ext_root = self.find(ext);
        self.spell_out(ext_root);
        if !matches!(
            self.descriptors[ext_root].content,
            Content::Structure(FlatType::Record(..))
        ) {
            return (row, ext);
        }

        // A chain of extensions: flatten it, nearest level winning.
        let mut fields = (*row).clone();
        let mut current = ext;
        loop {
            let root = self.find(current);
            self.spell_out(root);
            let Content::Structure(FlatType::Record(more, next)) =
                &self.descriptors[root].content
            else {
                return (Row::new(fields), current);
            };
            let next = *next;
            // `Name` is an `Rc<str>`, so carrying the keys over is a refcount
            // bump rather than a string copy.
            for (name, field_var) in more.iter() {
                fields.entry(name.clone()).or_insert(*field_var);
            }
            current = next;
        }
    }

    /// Port of `Type.Unify.unifyRecord` — row-polymorphic record unification.
    fn unify_records(
        &mut self,
        a_root: Variable,
        b_root: Variable,
        fields1: Row,
        ext1: Variable,
        fields2: Row,
        ext2: Variable,
    ) -> Unify {
        let mut shared = Vec::new();
        let mut unique1 = BTreeMap::new();
        for (name, var) in fields1.iter() {
            match fields2.get(name) {
                Some(other) => shared.push((*var, *other)),
                None => {
                    unique1.insert(name.clone(), *var);
                }
            }
        }
        let unique2: BTreeMap<Name, Variable> = fields2
            .iter()
            .filter(|(name, _)| !fields1.contains_key(*name))
            .map(|(n, v)| (n.clone(), *v))
            .collect();

        if unique1.is_empty() && unique2.is_empty() {
            self.unify(ext1, ext2)?;
            for (x, y) in shared {
                self.unify(x, y)?;
            }
            // Both sides carry the same field names, so the flattened row is
            // the one already in hand. Re-gathering would rebuild an identical
            // map: `gather_fields` stops at the first non-record, so neither
            // extension was a record, and unifying two non-records cannot make
            // one — nothing new can have appeared in the row.
            let final_ext = self.find(ext1);
            self.merge(
                a_root,
                b_root,
                Content::Structure(FlatType::Record(fields1, final_ext)),
            );
            return Ok(());
        } else if unique1.is_empty() {
            // Side 1 is missing fields that side 2 has: its extension must
            // provide them.
            let sub_record = self.fresh(Content::Structure(FlatType::Record(Row::new(unique2), ext2)));
            self.unify(ext1, sub_record)?;
        } else if unique2.is_empty() {
            let sub_record = self.fresh(Content::Structure(FlatType::Record(Row::new(unique1), ext1)));
            self.unify(ext2, sub_record)?;
        } else {
            let shared_ext = self.fresh_var();
            let sub1 = self.fresh(Content::Structure(FlatType::Record(Row::new(unique1), shared_ext)));
            let sub2 = self.fresh(Content::Structure(FlatType::Record(Row::new(unique2), shared_ext)));
            self.unify(ext1, sub2)?;
            self.unify(ext2, sub1)?;
        }

        for (x, y) in shared {
            self.unify(x, y)?;
        }

        let (all_fields, final_ext) = self.gather_fields(a_root);
        self.merge(
            a_root,
            b_root,
            Content::Structure(FlatType::Record(all_fields, final_ext)),
        );
        Ok(())
    }

    fn unify_super_structure(
        &mut self,
        super_var: Variable,
        super_: Super,
        structure_var: Variable,
    ) -> Unify {
        let content = self.content(structure_var);
        let Content::Structure(flat) = &content else {
            return Err(self.mismatch(super_var, structure_var));
        };
        let ok = match super_ {
            Super::Number => is_number_type(flat),
            Super::Comparable => self.check_comparable(flat)?,
            Super::Appendable => self.check_appendable(flat),
            Super::CompAppend => self.check_compappend(flat)?,
        };
        if ok {
            self.occurs_guard(super_var, structure_var)?;
            self.merge(structure_var, super_var, content);
            Ok(())
        } else {
            Err(self.mismatch(super_var, structure_var))
        }
    }

    fn check_comparable(&mut self, flat: &FlatType) -> Result<bool, UnifyError> {
        match flat {
            FlatType::App(home, name, args) => match (home.as_str(), name.as_str()) {
                ("Basics", "Int") | ("Basics", "Float") => Ok(true),
                ("String", "String") | ("Char", "Char") => Ok(true),
                ("List", "List") => {
                    let item = args[0];
                    let comparable_item =
                        self.fresh(Content::FlexSuper(Super::Comparable, None));
                    self.unify(item, comparable_item)?;
                    Ok(true)
                }
                _ => Ok(false),
            },
            FlatType::Tuple(a, b, c) => {
                for var in [Some(*a), Some(*b), *c].into_iter().flatten() {
                    let comparable_item =
                        self.fresh(Content::FlexSuper(Super::Comparable, None));
                    self.unify(var, comparable_item)?;
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn check_appendable(&mut self, flat: &FlatType) -> bool {
        matches!(
            flat,
            FlatType::App(home, name, _)
                if (home.as_str(), name.as_str()) == ("String", "String")
                    || (home.as_str(), name.as_str()) == ("List", "List")
        )
    }

    fn check_compappend(&mut self, flat: &FlatType) -> Result<bool, UnifyError> {
        match flat {
            FlatType::App(home, name, args) => match (home.as_str(), name.as_str()) {
                ("String", "String") => Ok(true),
                ("List", "List") => {
                    let comparable_item =
                        self.fresh(Content::FlexSuper(Super::Comparable, None));
                    self.unify(args[0], comparable_item)?;
                    Ok(true)
                }
                _ => Ok(false),
            },
            _ => Ok(false),
        }
    }

    /// Occurs check: `var` must not appear inside `structure`.
    fn occurs_guard(&mut self, var: Variable, structure: Variable) -> Unify {
        if self.occurs(var, structure) {
            Err(UnifyError {
                message: "This value has an infinite type — it contains itself.".to_string(),
            })
        } else {
            Ok(())
        }
    }

    /// Whether `needle` appears anywhere inside `haystack`.
    ///
    /// Run on every binding of a variable to a structure, so it is the
    /// hottest thing in the checker and worth the care. Three things matter:
    /// the walk keeps a visited set, because a type is a DAG and shared
    /// substructure would otherwise be re-walked once per path into it; it
    /// reads each descriptor by reference rather than through `content()`,
    /// which clones the whole `FlatType` (a record's field map included); and
    /// it reuses its two scratch buffers across calls instead of allocating a
    /// child vector per node.
    fn occurs(&mut self, needle: Variable, haystack: Variable) -> bool {
        let needle_root = self.find(needle);
        let mut stack = std::mem::take(&mut self.occurs_stack);
        let mut seen = std::mem::take(&mut self.occurs_seen);
        stack.clear();
        seen.clear();
        stack.push(haystack);

        let mut found = false;
        while let Some(var) = stack.pop() {
            let root = self.find(var);
            if root == needle_root {
                found = true;
                break;
            }
            if !seen.insert(root) {
                continue;
            }
            // A variable cannot be inside a type that has none.
            if self.descriptors[root].closed.is_some() {
                continue;
            }
            if let Content::Structure(flat) = &self.descriptors[root].content {
                push_children(flat, &mut stack);
            }
        }

        self.occurs_stack = stack;
        self.occurs_seen = seen;
        found
    }

    fn mismatch(&mut self, a: Variable, b: Variable) -> UnifyError {
        let left = self.render(a);
        let right = self.render(b);
        UnifyError {
            message: format!("`{}` vs `{}`", left, right),
        }
    }

    // RENDERING — port of `Type.Error` / `Reporting.Render.Type` (simplified)

    pub fn render(&mut self, var: Variable) -> String {
        let mut names = NameGenerator::new();
        self.render_help(var, &mut names, false)
    }

    fn render_help(&mut self, var: Variable, names: &mut NameGenerator, parens: bool) -> String {
        let root = self.find(var);
        match self.content(root) {
            Content::FlexVar(Some(name)) | Content::RigidVar(name) => name.to_string(),
            Content::RigidSuper(_, name) => name.to_string(),
            Content::FlexVar(None) => names.name_for(root),
            Content::FlexSuper(super_, _) => super_.name().to_string(),
            Content::Error => "?".to_string(),
            Content::Closed(_) => unreachable!("content() spells closed types out"),
            Content::Structure(flat) => match flat {
                FlatType::App(_, name, args) => {
                    if args.is_empty() {
                        name.to_string()
                    } else {
                        let rendered: Vec<String> = args
                            .iter()
                            .map(|&arg| self.render_help(arg, names, true))
                            .collect();
                        let s = format!("{} {}", name, rendered.join(" "));
                        if parens {
                            format!("({})", s)
                        } else {
                            s
                        }
                    }
                }
                FlatType::Fun(arg, result) => {
                    let s = format!(
                        "{} -> {}",
                        self.render_fun_arg(arg, names),
                        self.render_help(result, names, false)
                    );
                    if parens {
                        format!("({})", s)
                    } else {
                        s
                    }
                }
                FlatType::EmptyRecord => "{}".to_string(),
                FlatType::Record(..) => {
                    let (fields, ext) = self.gather_fields(root);
                    let rendered: Vec<String> = fields
                        .iter()
                        .map(|(name, &field_var)| {
                            format!(
                                "{} : {}",
                                name,
                                self.render_help(field_var, names, false)
                            )
                        })
                        .collect();
                    match self.content(ext) {
                        Content::Structure(FlatType::EmptyRecord) => {
                            format!("{{ {} }}", rendered.join(", "))
                        }
                        _ => {
                            let ext_name = self.render_help(ext, names, false);
                            format!("{{ {} | {} }}", ext_name, rendered.join(", "))
                        }
                    }
                }
                FlatType::Unit => "()".to_string(),
                FlatType::Tuple(a, b, c) => {
                    let mut parts = vec![
                        self.render_help(a, names, false),
                        self.render_help(b, names, false),
                    ];
                    if let Some(c) = c {
                        parts.push(self.render_help(c, names, false));
                    }
                    format!("( {} )", parts.join(", "))
                }
            },
        }
    }

    fn render_fun_arg(&mut self, arg: Variable, names: &mut NameGenerator) -> String {
        let root = self.find(arg);
        let needs_parens = matches!(
            self.content(root),
            Content::Structure(FlatType::Fun(..))
        );
        self.render_help(arg, names, needs_parens)
    }
}

fn is_number_type(flat: &FlatType) -> bool {
    matches!(
        flat,
        FlatType::App(home, name, _)
            if home.as_str() == "Basics" && (name.as_str() == "Int" || name.as_str() == "Float")
    )
}

/// Does a rigid variable with constraint `rigid` satisfy a flexible
/// constraint `flex`? (`number` is comparable; `compappend` is both
/// comparable and appendable.)
fn rigid_satisfies(rigid: Super, flex: Super) -> bool {
    use Super::*;
    rigid == flex
        || matches!(
            (rigid, flex),
            (Number, Comparable) | (CompAppend, Comparable) | (CompAppend, Appendable)
        )
}

fn combine_supers(a: Super, b: Super) -> Option<Super> {
    use Super::*;
    match (a, b) {
        (x, y) if x == y => Some(x),
        (Number, Comparable) | (Comparable, Number) => Some(Number),
        (Appendable, Comparable) | (Comparable, Appendable) => Some(CompAppend),
        (CompAppend, Comparable) | (Comparable, CompAppend) => Some(CompAppend),
        (CompAppend, Appendable) | (Appendable, CompAppend) => Some(CompAppend),
        _ => None,
    }
}

/// Append a structure's immediate children to `out`, allocating nothing.
fn push_children(flat: &FlatType, out: &mut Vec<Variable>) {
    match flat {
        FlatType::App(_, _, args) => out.extend_from_slice(args),
        FlatType::Fun(arg, result) => {
            out.push(*arg);
            out.push(*result);
        }
        FlatType::EmptyRecord | FlatType::Unit => {}
        FlatType::Record(fields, ext) => {
            out.extend(fields.values().copied());
            out.push(*ext);
        }
        FlatType::Tuple(a, b, c) => {
            out.push(*a);
            out.push(*b);
            out.extend(*c);
        }
    }
}

pub fn flat_children(flat: &FlatType) -> Vec<Variable> {
    match flat {
        FlatType::App(_, _, args) => args.clone(),
        FlatType::Fun(arg, result) => vec![*arg, *result],
        FlatType::EmptyRecord | FlatType::Unit => vec![],
        FlatType::Record(fields, ext) => {
            let mut children: Vec<Variable> = fields.values().copied().collect();
            children.push(*ext);
            children
        }
        FlatType::Tuple(a, b, c) => {
            let mut children = vec![*a, *b];
            children.extend(*c);
            children
        }
    }
}

/// Generates the `a`, `b`, `c`... names for anonymous type variables when
/// rendering error messages.
struct NameGenerator {
    assigned: std::collections::HashMap<Variable, String>,
    next: usize,
}

impl NameGenerator {
    fn new() -> NameGenerator {
        NameGenerator {
            assigned: std::collections::HashMap::new(),
            next: 0,
        }
    }

    fn name_for(&mut self, var: Variable) -> String {
        if let Some(name) = self.assigned.get(&var) {
            return name.clone();
        }
        let mut n = self.next;
        self.next += 1;
        let mut name = String::new();
        loop {
            name.insert(0, (b'a' + (n % 26) as u8) as char);
            n /= 26;
            if n == 0 {
                break;
            }
            n -= 1;
        }
        self.assigned.insert(var, name.clone());
        name
    }
}

// ---------------------------------------------------- snapshots for reporting

/// Freeze a pool variable as a `reporting::type_error::ErrorType`, the shape
/// elm's reports compare and render. `names` is shared between the two sides of
/// a comparison so the same unnamed variable prints as the same letter in both.
impl Pool {
    pub fn to_error_type(&mut self, var: Variable, names: &mut ErrorTypeNames) -> ErrorType {
        self.to_error_type_help(var, names, &mut Vec::new())
    }

    fn to_error_type_help(
        &mut self,
        var: Variable,
        names: &mut ErrorTypeNames,
        seen: &mut Vec<Variable>,
    ) -> ErrorType {
        let root = self.find(var);
        // A variable reached while already being expanded is a cycle; elm
        // prints ∞ there rather than looping.
        if seen.contains(&root) {
            return ErrorType::Infinite;
        }
        seen.push(root);
        let result = match self.content(root) {
            Content::FlexVar(Some(name)) => ErrorType::FlexVar(name.to_string()),
            Content::FlexVar(None) => ErrorType::FlexVar(names.name_for(root)),
            Content::FlexSuper(s, name) => ErrorType::FlexSuper(
                error_super(s),
                name.map(|n| n.to_string()).unwrap_or_else(|| s.name().to_string()),
            ),
            Content::RigidVar(name) => ErrorType::RigidVar(name.to_string()),
            Content::RigidSuper(s, name) => ErrorType::RigidSuper(error_super(s), name.to_string()),
            Content::Error => ErrorType::Error,
            Content::Closed(_) => unreachable!("content() spells closed types out"),
            Content::Structure(flat) => match flat {
                FlatType::App(home, name, args) => ErrorType::Type(
                    home.to_string(),
                    name.to_string(),
                    args.iter().map(|&a| self.to_error_type_help(a, names, seen)).collect(),
                ),
                FlatType::Fun(arg, result) => {
                    let first = self.to_error_type_help(arg, names, seen);
                    match self.to_error_type_help(result, names, seen) {
                        ErrorType::Lambda(b, c, rest) => {
                            let mut tail = vec![*c];
                            tail.extend(rest);
                            ErrorType::Lambda(Box::new(first), b, tail)
                        }
                        other => ErrorType::Lambda(Box::new(first), Box::new(other), Vec::new()),
                    }
                }
                FlatType::EmptyRecord => ErrorType::Record(BTreeMap::new(), Extension::Closed),
                FlatType::Record(..) => {
                    let (fields, ext) = self.gather_fields(root);
                    let mut out = BTreeMap::new();
                    for (name, field_var) in fields.iter() {
                        out.insert(name.to_string(), self.to_error_type_help(*field_var, names, seen));
                    }
                    let ext_root = self.find(ext);
                    let extension = match self.content(ext_root) {
                        Content::Structure(FlatType::EmptyRecord) => Extension::Closed,
                        Content::RigidVar(name) => Extension::RigidOpen(name.to_string()),
                        Content::FlexVar(Some(name)) => Extension::FlexOpen(name.to_string()),
                        _ => Extension::FlexOpen(names.name_for(ext_root)),
                    };
                    ErrorType::Record(out, extension)
                }
                FlatType::Unit => ErrorType::Unit,
                FlatType::Tuple(a, b, c) => ErrorType::Tuple(
                    Box::new(self.to_error_type_help(a, names, seen)),
                    Box::new(self.to_error_type_help(b, names, seen)),
                    c.map(|c| Box::new(self.to_error_type_help(c, names, seen))),
                ),
            },
        };
        seen.pop();
        result
    }
}

fn error_super(s: Super) -> ErrorSuper {
    match s {
        Super::Number => ErrorSuper::Number,
        Super::Comparable => ErrorSuper::Comparable,
        Super::Appendable => ErrorSuper::Appendable,
        Super::CompAppend => ErrorSuper::CompAppend,
    }
}

/// Variable naming shared across the two sides of one comparison.
#[derive(Default)]
pub struct ErrorTypeNames {
    assigned: std::collections::HashMap<Variable, String>,
    next: usize,
}

impl ErrorTypeNames {
    pub fn new() -> ErrorTypeNames {
        ErrorTypeNames::default()
    }

    fn name_for(&mut self, var: Variable) -> String {
        if let Some(name) = self.assigned.get(&var) {
            return name.clone();
        }
        let mut n = self.next;
        self.next += 1;
        let mut name = String::new();
        loop {
            name.insert(0, (b'a' + (n % 26) as u8) as char);
            if n < 26 {
                break;
            }
            n = n / 26 - 1;
        }
        self.assigned.insert(var, name.clone());
        name
    }
}
