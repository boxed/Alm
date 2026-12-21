//! The incremental build cache: what a module compiled to, so the next build
//! does not compile it again.
//!
//! One file per module under `.alm-stuff/`, holding everything a later build
//! needs from that module *without* looking at its source again: its interface
//! (for checking the modules that import it), the JavaScript it generated, the
//! names it exports, and its lint warnings. A module is reused when its own
//! source is unchanged **and** every interface it was checked against is
//! unchanged — the second half is what makes this safe, since a dependency
//! whose types changed can invalidate a dependent whose text did not.
//!
//! Everything else is treated as a miss rather than as something to reason
//! about: a missing file, a short read, a bad magic number, a format version
//! from another build, a different compiler binary. A miss only costs time, so
//! the cache never has to be *repaired* — but a wrong hit would be a wrong
//! program, which is why invalidation is deliberately blunt.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::ast::canonical as can;
use crate::ast::source::Associativity;
use crate::data::Name;
use crate::interface::{BinopDef, Interface};
use crate::reporting::annotation::{Position, Region};
use crate::reporting::Report;

/// Bump when anything about the format — or about what the fields *mean* —
/// changes. Old entries then miss instead of being misread.
const FORMAT_VERSION: u32 = 3;
const MAGIC: &[u8; 4] = b"ALMC";

/// The cache directory for a project. Versioned, so a format change starts a
/// new directory rather than colliding with entries it cannot read.
pub fn dir_for(project_root: &Path) -> PathBuf {
    project_root.join(".alm-stuff").join(format!("v{FORMAT_VERSION}"))
}

/// Module entries live under the kind of thing they hold — `js` for a compiled
/// module chunk, `check` for type-checker output. They are keyed by module path,
/// so without this a wasm build and a JavaScript build would take turns
/// overwriting each other's entries and neither would ever hit. The module
/// graph sits above both, since the project's shape is the same either way.
pub fn entries_dir(dir: &Path, kind: &str) -> PathBuf {
    dir.join(kind)
}

/// A fingerprint every entry is stamped with: change it and the whole cache
/// misses.
///
/// The compiler's own identity is in here (the executable's length and
/// modification time), so rebuilding alm invalidates every entry. That is the
/// difference between a cache that is merely fast and one that is trustworthy
/// while the compiler is being worked on: a code-generation change would
/// otherwise leave stale JavaScript in place, and the resulting bug would look
/// like it came from the source rather than from the cache.
pub fn fingerprint(flags: &[(&str, &str)]) -> u64 {
    let mut h = std::hash::DefaultHasher::new();
    FORMAT_VERSION.hash(&mut h);
    if let Ok(exe) = std::env::current_exe() {
        if let Ok(meta) = std::fs::metadata(&exe) {
            meta.len().hash(&mut h);
            if let Ok(modified) = meta.modified() {
                if let Ok(since) = modified.duration_since(std::time::UNIX_EPOCH) {
                    since.as_nanos().hash(&mut h);
                }
            }
        }
    }
    for (key, value) in flags {
        key.hash(&mut h);
        value.hash(&mut h);
    }
    // The environment, where it can change what gets built: every `ALM_`
    // switch (they turn passes off, swap the runtime, ask for dumps) and where
    // packages are read from. None of them is worth a stale build to someone
    // in the middle of finding out what one does.
    let mut switches: Vec<(String, String)> = std::env::vars_os()
        .filter_map(|(key, value)| {
            let key = key.into_string().ok()?;
            let counts = key == "ELM_HOME"
                || (key.starts_with("ALM_") && key != "ALM_TIMING" && key != "ALM_JOBS");
            counts.then(|| (key, value.to_string_lossy().into_owned()))
        })
        .collect();
    switches.sort();
    switches.hash(&mut h);
    h.finish()
}

pub fn hash_str(text: &str) -> u64 {
    let mut h = std::hash::DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

pub fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut h = std::hash::DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

/// What one module contributed to the last build.
pub struct Entry {
    pub source_hash: u64,
    /// The interfaces this module was checked against, by name and content
    /// hash. A dependency that now hashes differently makes this entry stale
    /// even when the module's own text is untouched.
    pub deps: Vec<(Name, u64)>,
    /// The hash of `interface` as serialized here — what dependents record.
    pub interface_hash: u64,
    /// Left encoded until something asks for it. A build where nothing changed
    /// never asks: interfaces exist to check modules *against*, and there is
    /// nothing to check. Decoding all of them anyway was half the time of a
    /// no-op build on a 360-module project.
    pub interface: LazyInterface,
    /// The module's slice of the bundle, ready to concatenate.
    pub javascript: String,
    /// Top-level names, in declaration order, for the `Elm` exports object.
    pub exports: Vec<Name>,
    /// Whether the module mentions `Debug` — the `--optimize` check needs this
    /// and has no AST to look at when the module is reused.
    pub uses_debug: bool,
    /// Lint warnings, minus the path and source text, which the build already
    /// has in hand for every module it loaded.
    pub warnings: Vec<Report>,
}

/// An interface that has been read but not decoded.
pub struct LazyInterface {
    bytes: Vec<u8>,
}

impl LazyInterface {
    /// Decode it. Returns `None` if the bytes do not parse, which the caller
    /// must treat as a cache miss like any other.
    pub fn decode(&self) -> Option<Interface> {
        decode_interface(&self.bytes)
    }

    /// The encoding itself, for handing to whoever will decode it.
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }
}

/// An interface as bytes. This is what a cache entry holds, what dependents
/// hash, and — since an `Interface` is built on `Rc` and cannot leave the
/// thread that made it — how one crosses to another thread.
pub fn encode_interface(interface: &Interface) -> Vec<u8> {
    let mut w = Writer::default();
    w.interface(interface);
    w.bytes
}

/// The inverse of `encode_interface`; `None` if the bytes are not exactly one.
pub fn decode_interface(bytes: &[u8]) -> Option<Interface> {
    let mut r = Reader { bytes, at: 0 };
    let interface = r.interface()?;
    (r.at == bytes.len()).then_some(interface)
}

/// Where a module's entry lives. Keyed by the module's canonical *path*, not
/// its name: two packages can each declare a `Json.Decode`, and they are
/// different modules with different interfaces.
fn entry_path(dir: &Path, module_path: &Path) -> PathBuf {
    let mut h = std::hash::DefaultHasher::new();
    module_path.hash(&mut h);
    dir.join(format!("{:016x}.almc", h.finish()))
}

pub fn load(dir: &Path, module_path: &Path, fingerprint: u64) -> Option<Entry> {
    let bytes = std::fs::read(entry_path(dir, module_path)).ok()?;
    let mut r = Reader { bytes: &bytes, at: 0 };
    if r.take(4)? != MAGIC || r.u32()? != FORMAT_VERSION || r.u64()? != fingerprint {
        return None;
    }
    let entry = Entry {
        source_hash: r.u64()?,
        deps: r.vec(|r| Some((r.name()?, r.u64()?)))?,
        interface_hash: r.u64()?,
        interface: LazyInterface {
            bytes: {
                let len = r.u32()? as usize;
                r.take(len)?.to_vec()
            },
        },
        javascript: r.string()?,
        exports: r.vec(|r| r.name())?,
        uses_debug: r.u8()? != 0,
        warnings: r.vec(|r| r.report())?,
    };
    // A truncated or padded entry means the writer and reader disagree about
    // the format; refuse it rather than trust the part that happened to parse.
    if r.at != bytes.len() {
        return None;
    }
    Some(entry)
}

/// Serialize an interface on its own, to hash it. Dependents record this hash,
/// so it has to be exactly what `store` writes.
pub fn interface_hash(interface: &Interface) -> u64 {
    hash_bytes(&encode_interface(interface))
}

/// What `store` writes. Separate from `Entry` because a fresh build has a real
/// `Interface` in hand, while a build reading the cache has bytes it may never
/// need to decode.
pub struct Stored<'a> {
    pub source_hash: u64,
    pub deps: &'a [(Name, u64)],
    pub interface_hash: u64,
    /// Already encoded (`encode_interface`): the caller needed the bytes for
    /// the hash anyway.
    pub interface: &'a [u8],
    pub javascript: &'a str,
    pub exports: &'a [Name],
    pub uses_debug: bool,
    pub warnings: &'a [Report],
}

pub fn store(dir: &Path, module_path: &Path, fingerprint: u64, entry: &Stored) {
    let mut w = Writer::default();
    w.bytes.extend_from_slice(MAGIC);
    w.u32(FORMAT_VERSION);
    w.u64(fingerprint);
    w.u64(entry.source_hash);
    w.vec(entry.deps, |w, (name, hash)| {
        w.name(name);
        w.u64(*hash);
    });
    w.u64(entry.interface_hash);
    w.u32(entry.interface.len() as u32);
    w.bytes.extend_from_slice(entry.interface);
    w.string(entry.javascript);
    w.vec(entry.exports, |w, name| w.name(name));
    w.u8(entry.uses_debug as u8);
    w.vec(entry.warnings, |w, report| w.report(report));

    // Failing to write is not a build failure: the next build just misses.
    // Write-then-rename so a build killed mid-write cannot leave a torn entry
    // behind (a torn entry would be rejected on read, but only after the
    // partial file had displaced a good one).
    write_atomically(dir, &entry_path(dir, module_path), &w.bytes);
}

/// Failing to write is not a build failure: the next build just misses.
/// Write-then-rename, so a build killed mid-write cannot leave a torn entry
/// behind — a torn entry would be rejected on read, but only after the partial
/// file had displaced a good one.
fn write_atomically(dir: &Path, path: &Path, bytes: &[u8]) {
    let temporary = path.with_extension("tmp");
    // Straight to the write: the directory is there for every entry but the
    // first, and asking each time cost a build more than the writing did.
    if std::fs::write(&temporary, bytes).is_err() {
        if !prepare(dir) || std::fs::write(&temporary, bytes).is_err() {
            return;
        }
    }
    let _ = std::fs::rename(&temporary, path);
}

/// Where a project keeps what a native build links every program with. Beside
/// the versioned directories and not in one: those files change with the
/// compiler's runtime, not with the cache format.
pub fn link_inputs_dir(project_root: &Path) -> Option<PathBuf> {
    let dir = project_root.join(".alm-stuff").join("native");
    prepare(&dir).then_some(dir)
}

/// Create a cache directory, and tell git to leave the cache alone.
fn prepare(dir: &Path) -> bool {
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    // The cache ignores itself, so nobody has to remember to ignore it and no
    // project ends up with build output committed. Cargo does the same for
    // `target/`. At the top of `.alm-stuff` rather than inside the versioned
    // directory, so a later format version is covered without being asked.
    let mut root = dir;
    while root.file_name().is_some_and(|n| n != ".alm-stuff") {
        match root.parent() {
            Some(parent) => root = parent,
            None => break,
        }
    }
    let ignore = root.join(".gitignore");
    if !ignore.exists() {
        let _ = std::fs::write(&ignore, "# Created by alm. Build cache; safe to delete.\n*\n");
    }
    true
}

// ------------------------------------------------------------------ writing

#[derive(Default)]
struct Writer {
    bytes: Vec<u8>,
}

impl Writer {
    fn u8(&mut self, n: u8) {
        self.bytes.push(n);
    }
    fn u32(&mut self, n: u32) {
        self.bytes.extend_from_slice(&n.to_le_bytes());
    }
    fn u64(&mut self, n: u64) {
        self.bytes.extend_from_slice(&n.to_le_bytes());
    }
    fn string(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.bytes.extend_from_slice(s.as_bytes());
    }
    fn name(&mut self, n: &Name) {
        self.string(n.as_str());
    }
    fn vec<T>(&mut self, items: &[T], mut each: impl FnMut(&mut Self, &T)) {
        self.u32(items.len() as u32);
        for item in items {
            each(self, item);
        }
    }
    /// Maps and sets are written in SORTED key order. Their iteration order is
    /// not stable between runs, and these bytes are hashed — an unsorted write
    /// would make a module's interface hash differ from itself and invalidate
    /// every dependent on every build.
    fn map<V>(&mut self, m: &HashMap<Name, V>, mut each: impl FnMut(&mut Self, &V)) {
        let mut keys: Vec<&Name> = m.keys().collect();
        keys.sort();
        self.u32(keys.len() as u32);
        for key in keys {
            self.name(key);
            each(self, &m[key]);
        }
    }
    fn set(&mut self, s: &HashSet<Name>) {
        let mut names: Vec<&Name> = s.iter().collect();
        names.sort();
        self.vec(&names, |w, n| w.name(n));
    }

    fn region(&mut self, r: &Region) {
        self.u32(r.start.row);
        self.u32(r.start.col);
        self.u32(r.end.row);
        self.u32(r.end.col);
    }

    fn union(&mut self, u: &can::Union, types: &mut TypeTable) {
        self.name(&u.name);
        self.vec(&u.vars, |w, v| w.name(v));
        self.vec(&u.ctors, |w, c| {
            w.name(&c.name);
            w.u32(c.index);
            w.vec(&c.args, |w, a| w.u32(types.intern(a)));
            w.region(&c.region);
        });
    }

    /// An interface: the table of every distinct type in it, then the
    /// interface itself, naming its types by their place in the table.
    ///
    /// An application's interfaces say the same few types over and over —
    /// every function that touches the model spells the whole model out,
    /// since aliases are expanded by the time a type gets here. Written as
    /// trees, the interfaces of a 59k-line project were 14 MB, and every
    /// thread of a build decoded its own copy of them. As a table each
    /// distinct type is written once and decoded once, and what is decoded
    /// shares structure the way the checker wants it to.
    ///
    /// Everything is visited in sorted order, so the table — and with it the
    /// bytes, which dependents hash — depends only on what the interface says.
    fn interface(&mut self, i: &Interface) {
        let mut types = TypeTable::default();
        let mut body = Writer::default();
        body.map(&i.values, |w, t| w.u32(types.intern(t)));
        body.set(&i.value_names);
        body.map(&i.unions, |w, u| w.union(u, &mut types));
        body.set(&i.open_unions);
        body.map(&i.aliases, |w, (vars, alias)| {
            w.vec(vars, |w, v| w.name(v));
            w.u32(types.intern(alias));
        });
        body.map(&i.binops, |w, b| {
            w.u8(match b.associativity {
                Associativity::Left => 0,
                Associativity::Non => 1,
                Associativity::Right => 2,
            });
            w.u8(b.precedence);
            w.name(&b.function);
            match &b.tipe {
                Some(t) => {
                    w.u8(1);
                    w.u32(types.intern(t));
                }
                None => w.u8(0),
            }
        });
        self.type_table(&types);
        self.bytes.extend_from_slice(&body.bytes);
    }

    /// Every node of a table, in order: a node only refers to earlier ones.
    fn type_table(&mut self, table: &TypeTable) {
        self.u32(table.nodes.len() as u32);
        for node in &table.nodes {
            match node {
                TypeNode::Var(n) => {
                    self.u8(0);
                    self.name(n);
                }
                TypeNode::Lambda(a, b) => {
                    self.u8(1);
                    self.u32(*a);
                    self.u32(*b);
                }
                TypeNode::Type(home, name, args) => {
                    self.u8(2);
                    self.name(home);
                    self.name(name);
                    self.vec(args, |w, a| w.u32(*a));
                }
                TypeNode::Record(fields, ext) => {
                    self.u8(3);
                    self.vec(fields, |w, (n, i)| {
                        w.name(n);
                        w.u32(*i);
                    });
                    match ext {
                        Some(n) => {
                            self.u8(1);
                            self.name(n);
                        }
                        None => self.u8(0),
                    }
                }
                TypeNode::Unit => self.u8(4),
                TypeNode::Tuple(a, b, c) => {
                    self.u8(5);
                    self.u32(*a);
                    self.u32(*b);
                    match c {
                        Some(c) => {
                            self.u8(1);
                            self.u32(*c);
                        }
                        None => self.u8(0),
                    }
                }
            }
        }
    }

    fn report(&mut self, r: &Report) {
        self.string(&r.title);
        self.region(&r.region);
        self.string(&r.message);
    }
}

// ------------------------------------------------------------------ reading

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let out = self.bytes.get(self.at..self.at + n)?;
        self.at += n;
        Some(out)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn string(&mut self) -> Option<String> {
        let len = self.u32()? as usize;
        std::str::from_utf8(self.take(len)?).ok().map(str::to_string)
    }
    fn name(&mut self) -> Option<Name> {
        let len = self.u32()? as usize;
        Some(Name::from(std::str::from_utf8(self.take(len)?).ok()?))
    }
    fn vec<T>(&mut self, mut each: impl FnMut(&mut Self) -> Option<T>) -> Option<Vec<T>> {
        let len = self.u32()? as usize;
        // A corrupt length must not make this allocate gigabytes before it
        // fails: the count cannot exceed what is left to read.
        if len > self.bytes.len() - self.at {
            return None;
        }
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            out.push(each(self)?);
        }
        Some(out)
    }
    fn map<V>(&mut self, mut each: impl FnMut(&mut Self) -> Option<V>) -> Option<HashMap<Name, V>> {
        let pairs = self.vec(|r| Some((r.name()?, each(r)?)))?;
        Some(pairs.into_iter().collect())
    }
    fn set(&mut self) -> Option<HashSet<Name>> {
        Some(self.vec(|r| r.name())?.into_iter().collect())
    }
    fn option<T>(&mut self, each: impl FnOnce(&mut Self) -> Option<T>) -> Option<Option<T>> {
        match self.u8()? {
            0 => Some(None),
            1 => Some(Some(each(self)?)),
            _ => None,
        }
    }

    fn region(&mut self) -> Option<Region> {
        Some(Region::new(
            Position::new(self.u32()?, self.u32()?),
            Position::new(self.u32()?, self.u32()?),
        ))
    }

    fn union(&mut self, types: &Types) -> Option<can::Union> {
        Some(can::Union {
            name: self.name()?,
            vars: self.vec(|r| r.name())?,
            ctors: self.vec(|r| {
                Some(can::UnionCtor {
                    name: r.name()?,
                    index: r.u32()?,
                    args: r.vec(|r| types.get(r.u32()?))?,
                    region: r.region()?,
                })
            })?,
        })
    }

    fn interface(&mut self) -> Option<Interface> {
        let types = self.type_table()?;
        Some(Interface {
            values: self.map(|r| types.get(r.u32()?))?,
            value_names: self.set()?,
            unions: self.map(|r| r.union(&types))?,
            open_unions: self.set()?,
            aliases: self.map(|r| Some((r.vec(|r| r.name())?, types.get(r.u32()?)?)))?,
            binops: self.map(|r| {
                Some(BinopDef {
                    associativity: match r.u8()? {
                        0 => Associativity::Left,
                        1 => Associativity::Non,
                        2 => Associativity::Right,
                        _ => return None,
                    },
                    precedence: r.u8()?,
                    function: r.name()?,
                    tipe: r.option(|r| types.get(r.u32()?))?,
                })
            })?,
        })
    }

    /// A type table, front to back: every node's children are already built.
    fn type_table(&mut self) -> Option<Types> {
        let count = self.u32()? as usize;
        // A corrupt count must not allocate before it fails: a node is at
        // least a byte.
        if count > self.bytes.len() - self.at {
            return None;
        }
        let mut types = Types { built: Vec::with_capacity(count), shared: vec![None; count] };
        for _ in 0..count {
            let node = match self.u8()? {
                0 => can::Type::Var(self.name()?),
                1 => can::Type::Lambda(types.shared(self.u32()?)?, types.shared(self.u32()?)?),
                2 => can::Type::Type(
                    self.name()?,
                    self.name()?,
                    Rc::new(self.vec(|r| types.get(r.u32()?))?),
                ),
                3 => can::Type::Record(
                    Rc::new(self.vec(|r| Some((r.name()?, types.get(r.u32()?)?)))?),
                    self.option(|r| r.name())?,
                ),
                4 => can::Type::Unit,
                5 => can::Type::Tuple(
                    types.shared(self.u32()?)?,
                    types.shared(self.u32()?)?,
                    match self.option(|r| r.u32())? {
                        Some(i) => Some(types.shared(i)?),
                        None => None,
                    },
                ),
                _ => return None,
            };
            types.built.push(node);
        }
        Some(types)
    }

    fn report(&mut self) -> Option<Report> {
        Some(Report {
            title: self.string()?,
            region: self.region()?,
            message: self.string()?,
            elm: None,
        })
    }
}

// ------------------------------------------------------- the module graph

/// What a build learned about one file's *place in the project*, as opposed to
/// what it compiled to: the name it declares and the files its imports resolve
/// to. Cached because rediscovering it means reading and parsing every module
/// and re-resolving every import against the search path — on a 360-module
/// project that was 63 ms of a 150 ms incremental build, to arrive at the same
/// graph as last time.
pub struct GraphRecord {
    /// Modification time in nanoseconds since the epoch, and the file's length.
    /// Together these stand in for "unchanged". Unlike the per-module entries,
    /// which hash contents, this is a *timestamp* check — the whole point is to
    /// avoid reading the file. It is what elm, cargo and make all do, and it
    /// accepts one risk in exchange: a file swapped for a same-length variant
    /// with an older timestamp reads as untouched. `ALM_NO_CACHE=1` is the way
    /// out if that ever happens.
    pub mtime_ns: u64,
    pub size: u64,
    pub declared_name: Name,
    /// The source directory this file was found in, which decides where *its*
    /// imports are searched for. Only needed if the file turns out to have
    /// changed, but recorded so that case does not need a second pass.
    pub matched_dir: PathBuf,
    pub imports: Vec<(Name, PathBuf)>,
}

#[derive(Default)]
pub struct Graph {
    pub modules: HashMap<PathBuf, GraphRecord>,
}

/// `(mtime_ns, size)` for a path, or `None` if it cannot be stat'd — which
/// counts as changed.
pub fn stamp(path: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some((mtime as u64, meta.len()))
}

impl Graph {
    /// The record for `path`, if the file on disk is the one it describes.
    pub fn unchanged(&self, path: &Path) -> Option<&GraphRecord> {
        let record = self.modules.get(path)?;
        let (mtime_ns, size) = stamp(path)?;
        (record.mtime_ns == mtime_ns && record.size == size).then_some(record)
    }
}

fn graph_path(dir: &Path) -> PathBuf {
    dir.join("graph.almg")
}

pub fn load_graph(dir: &Path, fingerprint: u64) -> Option<Graph> {
    let bytes = std::fs::read(graph_path(dir)).ok()?;
    let mut r = Reader { bytes: &bytes, at: 0 };
    if r.take(4)? != MAGIC || r.u32()? != FORMAT_VERSION || r.u64()? != fingerprint {
        return None;
    }
    let records = r.vec(|r| {
        Some((
            PathBuf::from(r.string()?),
            GraphRecord {
                mtime_ns: r.u64()?,
                size: r.u64()?,
                declared_name: r.name()?,
                matched_dir: PathBuf::from(r.string()?),
                imports: r.vec(|r| Some((r.name()?, PathBuf::from(r.string()?))))?,
            },
        ))
    })?;
    (r.at == bytes.len()).then(|| Graph { modules: records.into_iter().collect() })
}

pub fn store_graph(dir: &Path, fingerprint: u64, graph: &Graph) {
    let mut w = Writer::default();
    w.bytes.extend_from_slice(MAGIC);
    w.u32(FORMAT_VERSION);
    w.u64(fingerprint);
    // Sorted, so the file is reproducible rather than following hash order.
    let mut paths: Vec<&PathBuf> = graph.modules.keys().collect();
    paths.sort();
    w.vec(&paths, |w, path| {
        let record = &graph.modules[*path];
        w.string(&path.display().to_string());
        w.u64(record.mtime_ns);
        w.u64(record.size);
        w.name(&record.declared_name);
        w.string(&record.matched_dir.display().to_string());
        w.vec(&record.imports, |w, (name, path)| {
            w.name(name);
            w.string(&path.display().to_string());
        });
    });

    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let path = graph_path(dir);
    let temporary = path.with_extension("tmp");
    if std::fs::write(&temporary, &w.bytes).is_ok() {
        let _ = std::fs::rename(&temporary, &path);
    }
}

// ------------------------------------------------- type checking (wasm/native)

/// What type checking one module produced. Cached for the back ends that need
/// more from the front end than its interface: monomorphization reads every
/// module's canonical AST *and* the type of every expression in it, so those
/// builds cannot reuse a module wholesale the way a JavaScript build can.
///
/// They can, though, skip the expensive half. Parsing and canonicalizing the
/// whole project costs ~74 ms where type checking costs ~711 ms, so the AST is
/// simply rebuilt from source every time and never serialized — which is what
/// keeps this small, since the canonical AST is 23 expression forms and 12
/// pattern forms of surface area to get exactly right.
pub struct CheckEntry {
    pub source_hash: u64,
    pub deps: Vec<(Name, u64)>,
    pub interface_hash: u64,
    /// The module's interface, encoded (`encode_interface`): what the modules
    /// importing it are handed, without this one's being put together again.
    pub interface: Vec<u8>,
    /// Every top-level definition's type.
    pub types: HashMap<Name, can::Type>,
    /// Every expression's type, keyed by source region.
    pub node_types: crate::data::fxhash::FxHashMap<Region, can::Type>,
    /// `can::Module::scalar_comparisons`, which the checker also produces.
    pub scalar_comparisons: HashSet<Region>,
}

pub struct CheckStored<'a> {
    pub source_hash: u64,
    pub deps: &'a [(Name, u64)],
    pub interface_hash: u64,
    pub interface: &'a [u8],
    pub types: &'a HashMap<Name, can::Type>,
    pub node_types: &'a crate::data::fxhash::FxHashMap<Region, can::Type>,
    pub scalar_comparisons: &'a HashSet<Region>,
}

/// Types are written once each and referred to by index afterwards.
///
/// This is what makes the whole thing viable. Written out node by node, the
/// per-expression type table of a 59k-line application is 11 million type nodes
/// — the same types over and over, since every `List.map` call site mentions
/// the same `List`, and inference shares them through `Rc` in memory. Hash-consed
/// it is **21 thousand** distinct types, a 520:1 collapse, and decoding rebuilds
/// the sharing instead of inflating 132 MB of duplicates.
#[derive(Default)]
struct TypeTable {
    nodes: Vec<TypeNode>,
    index: crate::data::fxhash::FxHashMap<TypeNode, u32>,
    /// Interning results keyed by `Rc` identity. Inference shares subtrees
    /// aggressively, so without this the walk re-descends the same type
    /// millions of times to reach the same answer — 11 million visits on a
    /// 59k-line project, which cost more than the type checking being cached.
    /// With it the walk sees each shared subtree once.
    by_pointer: crate::data::fxhash::FxHashMap<usize, u32>,
    /// The same, for argument and field lists behind `Rc<Vec<…>>`.
    lists: crate::data::fxhash::FxHashMap<usize, Vec<u32>>,
}

/// A decoded type table: each distinct type built once, and shared from there.
struct Types {
    built: Vec<can::Type>,
    /// The same types behind an `Rc`, for the parents that hold a child that
    /// way, made on first use so two parents of one child share it.
    shared: Vec<Option<Rc<can::Type>>>,
}

impl Types {
    fn get(&self, at: u32) -> Option<can::Type> {
        self.built.get(at as usize).cloned()
    }

    fn shared(&mut self, at: u32) -> Option<Rc<can::Type>> {
        let built = self.built.get(at as usize)?;
        let slot = self.shared.get_mut(at as usize)?;
        Some(slot.get_or_insert_with(|| Rc::new(built.clone())).clone())
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum TypeNode {
    Var(Name),
    Lambda(u32, u32),
    Type(Name, Name, Vec<u32>),
    Record(Vec<(Name, u32)>, Option<Name>),
    Unit,
    Tuple(u32, u32, Option<u32>),
}

impl TypeTable {
    /// The index for `tipe`, adding it (and anything under it) if new. Children
    /// are interned first, so a node only ever refers to smaller indices and a
    /// reader can build the table front to back in one pass.
    fn intern(&mut self, tipe: &can::Type) -> u32 {
        use can::Type::*;
        let node = match tipe {
            Var(n) => TypeNode::Var(n.clone()),
            Lambda(a, b) => TypeNode::Lambda(self.shared(a), self.shared(b)),
            Type(home, name, args) => {
                let args = self.shared_list(args, |table, t| table.intern(t));
                TypeNode::Type(home.clone(), name.clone(), args)
            }
            Record(fields, ext) => {
                let indices = self.shared_list(fields, |table, (_, t)| table.intern(t));
                let names = fields.iter().map(|(n, _)| n.clone());
                TypeNode::Record(names.zip(indices).collect(), ext.clone())
            }
            Unit => TypeNode::Unit,
            Tuple(a, b, c) => TypeNode::Tuple(
                self.shared(a),
                self.shared(b),
                c.as_ref().map(|c| self.shared(c)),
            ),
        };
        if let Some(&at) = self.index.get(&node) {
            return at;
        }
        let at = self.nodes.len() as u32;
        self.nodes.push(node.clone());
        self.index.insert(node, at);
        at
    }

    /// `intern`, answered from the pointer memo when this exact `Rc` has been
    /// seen before.
    fn shared(&mut self, tipe: &Rc<can::Type>) -> u32 {
        let key = Rc::as_ptr(tipe) as usize;
        if let Some(&at) = self.by_pointer.get(&key) {
            return at;
        }
        let at = self.intern(tipe);
        self.by_pointer.insert(key, at);
        at
    }

    /// The same for a shared list, whose elements are interned in order.
    fn shared_list<T>(
        &mut self,
        list: &Rc<Vec<T>>,
        mut each: impl FnMut(&mut Self, &T) -> u32,
    ) -> Vec<u32> {
        let key = Rc::as_ptr(list) as usize;
        if let Some(indices) = self.lists.get(&key) {
            return indices.clone();
        }
        let indices: Vec<u32> = list.iter().map(|item| each(self, item)).collect();
        self.lists.insert(key, indices.clone());
        indices
    }
}

pub fn load_check(dir: &Path, module_path: &Path, fingerprint: u64) -> Option<CheckEntry> {
    let bytes = std::fs::read(entry_path(dir, module_path)).ok()?;
    let mut r = Reader { bytes: &bytes, at: 0 };
    if r.take(4)? != MAGIC || r.u32()? != FORMAT_VERSION || r.u64()? != fingerprint {
        return None;
    }
    let source_hash = r.u64()?;
    let deps = r.vec(|r| Some((r.name()?, r.u64()?)))?;
    let interface_hash = r.u64()?;
    let interface = {
        let len = r.u32()? as usize;
        r.take(len)?.to_vec()
    };

    let table = r.type_table()?;

    let types = r
        .vec(|r| Some((r.name()?, r.u32()?)))?
        .into_iter()
        .map(|(n, i)| Some((n, table.get(i)?)))
        .collect::<Option<HashMap<_, _>>>()?;
    let node_types = r
        .vec(|r| Some((r.region()?, r.u32()?)))?
        .into_iter()
        .map(|(region, i)| Some((region, table.get(i)?)))
        .collect::<Option<crate::data::fxhash::FxHashMap<_, _>>>()?;
    let scalar_comparisons = r.vec(|r| r.region())?.into_iter().collect();

    (r.at == bytes.len()).then_some(CheckEntry {
        source_hash,
        deps,
        interface_hash,
        interface,
        types,
        node_types,
        scalar_comparisons,
    })
}

pub fn store_check(dir: &Path, module_path: &Path, fingerprint: u64, entry: &CheckStored) {
    let mut table = TypeTable::default();
    // Sorted, so the bytes do not follow hash order and an unchanged module
    // keeps producing the same file.
    let mut types: Vec<(&Name, u32)> =
        entry.types.iter().map(|(n, t)| (n, table.intern(t))).collect();
    types.sort_by(|a, b| a.0.cmp(b.0));
    let mut node_types: Vec<(&Region, u32)> =
        entry.node_types.iter().map(|(r, t)| (r, table.intern(t))).collect();
    node_types.sort_by_key(|(r, _)| (r.start.row, r.start.col, r.end.row, r.end.col));

    let mut w = Writer::default();
    w.bytes.extend_from_slice(MAGIC);
    w.u32(FORMAT_VERSION);
    w.u64(fingerprint);
    w.u64(entry.source_hash);
    w.vec(entry.deps, |w, (name, hash)| {
        w.name(name);
        w.u64(*hash);
    });
    w.u64(entry.interface_hash);
    w.u32(entry.interface.len() as u32);
    w.bytes.extend_from_slice(entry.interface);

    w.type_table(&table);

    w.vec(&types, |w, (name, at)| {
        w.name(name);
        w.u32(*at);
    });
    w.vec(&node_types, |w, (region, at)| {
        w.region(region);
        w.u32(*at);
    });
    let mut comparisons: Vec<&Region> = entry.scalar_comparisons.iter().collect();
    comparisons.sort();
    w.vec(&comparisons, |w, region| w.region(region));

    write_atomically(dir, &entry_path(dir, module_path), &w.bytes);
}

// ------------------------------------------------------------- no-op builds

/// A fingerprint of everything a build depended on, stored beside the output it
/// produced. If it still matches and the output is still there, the build has
/// nothing to do.
///
/// This is what a no-op costs, and for the back ends whose work is
/// whole-program it is the difference between a save that touched nothing
/// costing a second and costing nothing. Monomorphization and code generation
/// run over the entire program every time — no per-module cache reaches them —
/// so the only way to not pay for them is to not run them.
pub fn build_stamp(graph: &Graph, closure: &[PathBuf], fingerprint: u64) -> u64 {
    let mut h = std::hash::DefaultHasher::new();
    fingerprint.hash(&mut h);
    let mut paths: Vec<&PathBuf> = closure.iter().collect();
    paths.sort();
    for path in paths {
        path.hash(&mut h);
        if let Some(record) = graph.modules.get(path) {
            record.mtime_ns.hash(&mut h);
            record.size.hash(&mut h);
        }
    }
    h.finish()
}

/// Every module reachable from `entry` according to the graph, provided every
/// one of them is still exactly the file the graph recorded. `None` the moment
/// anything is missing or has moved — this is a fast path, not an analysis, and
/// the ordinary build handles every case it declines.
pub fn unchanged_closure(graph: &Graph, entry: &Path) -> Option<Vec<PathBuf>> {
    let entry = std::fs::canonicalize(entry).unwrap_or_else(|_| entry.to_path_buf());
    let mut seen = Vec::new();
    // By the bytes of the path: comparing two paths walks both a component at
    // a time, and looking each one up in the list so far did that tens of
    // thousands of times — most of what this check cost.
    let mut met: HashSet<std::ffi::OsString> = HashSet::new();
    let mut queue = vec![entry];
    while let Some(path) = queue.pop() {
        if !met.insert(path.as_os_str().to_os_string()) {
            continue;
        }
        // Bundled modules come from the compiler binary, which the fingerprint
        // already covers, and have no file to stat.
        let bundled = path.to_str().is_some_and(|p| p.starts_with("<builtin>/"));
        let record = graph.modules.get(&path);
        if !bundled {
            let record = record?;
            let (mtime_ns, size) = stamp(&path)?;
            if record.mtime_ns != mtime_ns || record.size != size {
                return None;
            }
        }
        seen.push(path.clone());
        if let Some(record) = record {
            queue.extend(record.imports.iter().map(|(_, to)| to.clone()));
        }
    }
    Some(seen)
}

fn stamps_path(dir: &Path, key: &str) -> PathBuf {
    let mut h = std::hash::DefaultHasher::new();
    key.hash(&mut h);
    dir.join(format!("{:016x}.almb", h.finish()))
}

pub fn load_build_stamp(dir: &Path, key: &str) -> Option<u64> {
    let bytes = std::fs::read(stamps_path(dir, key)).ok()?;
    let mut r = Reader { bytes: &bytes, at: 0 };
    if r.take(4)? != MAGIC || r.u32()? != FORMAT_VERSION {
        return None;
    }
    let stamp = r.u64()?;
    (r.at == bytes.len()).then_some(stamp)
}

pub fn store_build_stamp(dir: &Path, key: &str, stamp: u64) {
    let mut w = Writer::default();
    w.bytes.extend_from_slice(MAGIC);
    w.u32(FORMAT_VERSION);
    w.u64(stamp);
    write_atomically(dir, &stamps_path(dir, key), &w.bytes);
}
