//! Port of `Generate.JavaScript` — compile the canonical AST to JavaScript.
//!
//! Uses the same runtime conventions as Elm's kernel: `F2`/`A2` helpers for
//! curried functions, `{ $: 'Ctor', a: ..., b: ... }` objects for custom
//! types, cons cells for lists, and plain objects for records.

mod combinators;
pub mod comments;
pub(crate) mod list_cursor;
#[cfg(feature = "native")]
pub mod native;
pub mod sourcemap;
pub mod wasmgc;

use std::collections::{HashMap, HashSet};
use std::fmt::Write;

use crate::ast::canonical as can;
use crate::data::Name;
use crate::generate::list_cursor::{is_self_ref, SelfRef};
use crate::generate::sourcemap::{region_start, SourceMap};
use crate::reporting::Region;

pub const RUNTIME: &str = include_str!("runtime.js");

/// How hard LLVM should optimize the native backend's output. The LLVM stage (a
/// single-module `O2` pass over the whole monomorphized program) dominates
/// native build time — ~98% of it on a real app — so `Debug` trades runtime
/// speed for a much faster build, the way a native toolchain's debug profile
/// does. `Release` is the default.
///
/// It lives here rather than in `native` so the CLI can parse `--dev` in a
/// build compiled without that backend. The mapping onto LLVM's own levels is
/// in `native`, with the rest of the LLVM-facing code.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum OptLevel {
    /// `O0`: minimal passes, fastest build. For dev iteration.
    Debug,
    /// `O2`: full pipeline, fastest runtime. The default.
    Release,
}

/// The runtime source to embed. `ALM_RUNTIME_JS` overrides the compiled-in
/// kernel — used by the mutation test harness to inject mutated runtimes
/// without rebuilding the compiler.
fn runtime_source() -> String {
    match std::env::var("ALM_RUNTIME_JS") {
        Ok(path) => std::fs::read_to_string(path).expect("ALM_RUNTIME_JS must be readable"),
        Err(_) => RUNTIME.to_string(),
    }
}

pub fn generate(module: &can::Module) -> String {
    generate_project(std::slice::from_ref(module))
}

/// Generate a single JavaScript file from all the modules of a project,
/// given in dependency order (dependencies first).
pub fn generate_project(modules: &[can::Module]) -> String {
    generate_project_typed(modules, true)
}

/// Like [`generate_project_typed`] but also builds a Source Map v3. Tree-shaking
/// runs (honoring `ALM_NO_DCE`) and the map is remapped onto the shaken bundle,
/// so mapped JS is the same size as an ordinary build. Returns
/// `(javascript, source_map_json)`.
pub fn generate_project_typed_mapped(
    modules: &[can::Module],
    sources: &HashMap<Name, (String, String)>,
) -> (String, String) {
    let dce = std::env::var_os("ALM_NO_DCE").is_none();
    let (js, map) = gen_bundle(modules, dce, Some(sources), None);
    (js, map.unwrap_or_default())
}

/// Generate a bundle with dead-code elimination disabled — the whole runtime
/// kernel is emitted verbatim. Used by tests that reach into kernel internals
/// the app itself never references (e.g. `Elm.Kernel.HtmlAsJson`).
pub fn generate_no_dce(module: &can::Module) -> String {
    generate_project_typed(std::slice::from_ref(module), false)
}

/// Like `generate_project`, but saying whether to tree-shake unreachable
/// definitions out of the bundle (see `tree_shake`).
///
/// Comparison operators inline to native JS operators where the modules say
/// their operands are scalars (`can::Module::scalar_comparisons`).
pub fn generate_project_typed(modules: &[can::Module], dce: bool) -> String {
    gen_bundle(modules, dce, None, None).0
}

/// What the REPL wants printed after the bundle runs: a top-level binding, and
/// the type to show beside it.
pub struct ReplPrint {
    pub module: Name,
    pub value: Name,
    /// The type as it should read on screen, already laid out.
    pub type_text: String,
    pub ansi: bool,
}

/// The bundle plus a statement that prints one value with its type — elm's
/// `JS.generateForRepl`. The statement goes *inside* the bundle so it can see
/// the value's mangled name and the runtime's printer directly.
pub fn generate_repl(modules: &[can::Module], print: ReplPrint) -> String {
    gen_bundle(modules, false, None, Some(print)).0
}

/// The bundle generator. With `sources` present, builds a source map alongside
/// the JS (and the caller forces `dce` off, since tree-shaking would move the
/// positions the map records). Returns `(javascript, Option<source_map_json>)`.
fn gen_bundle(
    modules: &[can::Module],
    dce: bool,
    sources: Option<&HashMap<Name, (String, String)>>,
    repl: Option<ReplPrint>,
) -> (String, Option<String>) {
    let maps_on = sources.is_some();
    let mut gen = Generator {
        out: String::new(),
        module_name: None,
        temp_counter: 0,
        scalar_comparisons: HashSet::new(),
        cyclic_values: HashSet::new(),
        maps_on,
        sm: SourceMap::new(""),
        cur_line: 0,
        cur_col: 0,
        scanned: 0,
        src_idx: None,
        cursors: HashMap::new(),
        cursor_fn: None,
        pre: Vec::new(),
        hoist: false,
        depth: 0,
        fuse: combinators::Fuse::default(),
        paths: HashMap::new(),
    };

    write_preamble(&mut gen.out);
    let preamble_len = gen.out.len();

    let mut all_exports: Vec<(Name, Vec<Name>)> = Vec::new();
    for module in modules {
        let src_idx = sources
            .and_then(|s| s.get(&module.name))
            .map(|(path, content)| gen.sm.add_source(path, content));
        let exports = gen.emit_module(module, src_idx);
        all_exports.push((module.name.clone(), exports));
    }

    write_tail(&mut gen.out, &all_exports);
    if let Some(print) = repl {
        gen.out.push_str(&repl_print(&print));
    }
    gen.out.push_str("}).call(this);\n");

    return if dce {
        let (js, line_map) = tree_shake(&gen.out, preamble_len, maps_on);
        let map = maps_on.then(|| {
            gen.sm.remap_generated_lines(&line_map);
            gen.sm.to_json()
        });
        (js, map)
    } else {
        let map = maps_on.then(|| gen.sm.to_json());
        (gen.out, map)
    };
}

/// Everything before the first module: the runtime kernel and the tables
/// generated from the builtin lists. Identical for every build, which is what
/// lets a cached module chunk be concatenated onto it unchanged.
fn write_preamble(out: &mut String) {
    let mut gen = Generator {
        out: String::new(),
        module_name: None,
        temp_counter: 0,
        scalar_comparisons: HashSet::new(),
        cyclic_values: HashSet::new(),
        maps_on: false,
        sm: SourceMap::new(""),
        cur_line: 0,
        cur_col: 0,
        scanned: 0,
        src_idx: None,
        cursors: HashMap::new(),
        cursor_fn: None,
        pre: Vec::new(),
        hoist: false,
        depth: 0,
        fuse: combinators::Fuse::default(),
        paths: HashMap::new(),
    };
    gen.out.push_str("(function () {\n'use strict';\n\n");
    gen.out.push_str(&runtime_source());
    gen.out.push_str("\n// HIGHER-ARITY CURRY HELPERS\n");
    for n in 8..=64 {
        let params: Vec<String> = (0..n).map(|i| format!("v{}", i)).collect();
        writeln!(
            gen.out,
            "var F{} = function (fun) {{ return _Fn({}, fun); }};",
            n, n
        )
        .unwrap();
        writeln!(
            gen.out,
            "var A{} = function (f, {}) {{ return _An(f, [{}]); }};",
            n,
            params.join(", "),
            params.join(", ")
        )
        .unwrap();
    }
    gen.out.push_str("\n// BUILTIN UNION CONSTRUCTORS\n");
    for union in crate::builtins::UNIONS {
        // Bool/Order/Maybe/Result constructors are hand-written in the
        // runtime kernel.
        if matches!(union.module, "Basics" | "Maybe" | "Result") {
            continue;
        }
        let module_var = mangle_module(&Name::from(union.module));
        for (ctor_name, args) in union.ctors {
            emit_ctor(&mut gen.out, &module_var, ctor_name, args.len());
        }
    }
    gen.out.push_str("\n// HTML HELPERS (generated from the builtin tables)\n");
    for tag in crate::builtins::HTML_TAGS {
        let dom_tag = tag.trim_end_matches('_');
        writeln!(
            gen.out,
            "var $Html${} = _VDom_node('{}');",
            sanitize(tag),
            dom_tag
        )
        .unwrap();
    }
    // String properties. `href`/`src`/`action` carry a URI, which elm screens
    // for `javascript:` (and `data:text/html`) before setting — see _VDom_prop.
    for (attr, prop) in crate::builtins::HTML_STRING_PROPS {
        let sanitizer = match *attr {
            "href" | "action" => "_VDom_noJavaScriptUri",
            "src" => "_VDom_noJavaScriptOrHtmlUri",
            _ => "",
        };
        if sanitizer.is_empty() {
            writeln!(gen.out, "var $Html$Attributes${} = _VDom_prop('{}');", sanitize(attr), prop)
        } else {
            writeln!(
                gen.out,
                "var $Html$Attributes${} = function (v) {{ return {{ $: 'AProp', key: '{}', val: {}(v) }}; }};",
                sanitize(attr),
                prop,
                sanitizer
            )
        }
        .unwrap();
    }
    for (attr, name) in crate::builtins::HTML_STRING_ATTRS {
        writeln!(
            gen.out,
            "var $Html$Attributes${} = function (v) {{ return {{ $: 'AAttr', key: '{}', val: v }}; }};",
            sanitize(attr),
            name
        )
        .unwrap();
    }
    for (attr, prop) in crate::builtins::HTML_BOOL_ATTRS {
        writeln!(gen.out, "var $Html$Attributes${} = _VDom_prop('{}');", sanitize(attr), prop).unwrap();
    }
    for (attr, prop) in crate::builtins::HTML_CHAR_ATTRS {
        // A Char is a boxed one-character string; `+ ''` is String.fromChar.
        writeln!(
            gen.out,
            "var $Html$Attributes${} = function (c) {{ return {{ $: 'AProp', key: '{}', val: c + '' }}; }};",
            sanitize(attr),
            prop
        )
        .unwrap();
    }
    for (attr, name) in crate::builtins::HTML_INT_ATTRS {
        writeln!(
            gen.out,
            "var $Html$Attributes${} = function (n) {{ return {{ $: 'AAttr', key: '{}', val: String(n) }}; }};",
            sanitize(attr),
            name
        )
        .unwrap();
    }
    // elm's two off-pattern helpers: a Bool rendered "on"/"off", and an Int
    // rendered as a *string* property.
    writeln!(
        gen.out,
        "var $Html$Attributes$autocomplete = function (b) {{ return {{ $: 'AProp', key: 'autocomplete', val: b ? 'on' : 'off' }}; }};"
    )
    .unwrap();
    writeln!(
        gen.out,
        "var $Html$Attributes$start = function (n) {{ return {{ $: 'AProp', key: 'start', val: String(n) }}; }};"
    )
    .unwrap();
    writeln!(
        gen.out,
        "var $Html$Attributes$classList = function (pairs) {{ var names = []; for (var xs = pairs; xs.$ === '::'; xs = xs.b) {{ var d = xs.d; for (var i = xs.o, n = d.length; i < n; i++) {{ if (d[i].b) {{ names.push(d[i].a); }} }} }} return {{ $: 'AProp', key: 'className', val: names.join(' ') }}; }};"
    )
    .unwrap();
    writeln!(
        gen.out,
        "var $Html$Attributes$property = $VirtualDom$property;"
    )
    .unwrap();
    for tag in crate::builtins::SVG_TAGS {
        let dom_tag = tag.trim_end_matches('_');
        writeln!(
            gen.out,
            "var $Svg${} = _VDom_nodeNS('{}');",
            sanitize(tag),
            dom_tag
        )
        .unwrap();
    }
    for (attr, dom_name) in crate::builtins::SVG_ATTRS {
        writeln!(
            gen.out,
            "var $Svg$Attributes${} = function (v) {{ return {{ $: 'AAttr', key: '{}', val: v }}; }};",
            sanitize(attr),
            dom_name
        )
        .unwrap();
    }

    *out = std::mem::take(&mut gen.out);
}

/// The `Elm` object the bundle publishes: the entry module, which is the last
/// (every other is one it imports), with its `main`.
///
/// That is what elm publishes, and it is what the rest of the bundle hangs
/// by: `tree_shake` keeps what `Elm` comes to. Every definition of every
/// module used to be published here, which kept all of them: a library was
/// in the bundle whole however little of it the program used, and a
/// top-level value nothing used was still worked out when the page loaded
/// (so one that could not be, an unused `Debug.todo`, stopped the page where
/// elm's bundle does not have it at all).
///
/// `ALM_KEEP_UNREACHED` publishes every definition of every module as before,
/// `Elm.Module.name`, for something that is to call one from outside: the
/// benchmarks call each workload's `bench` that way.
fn write_tail(out: &mut String, all_exports: &[(Name, Vec<Name>)]) {
    let mut module_objects = String::new();
    if std::env::var_os("ALM_KEEP_UNREACHED").is_some() {
        for (module_name, exports) in all_exports {
            if !module_objects.is_empty() {
                module_objects.push_str(", ");
            }
            let module_var = mangle_module(module_name);
            let fields: Vec<String> = exports
                .iter()
                .map(|name| format!("'{}': _Platform_wrap({}${})", name, module_var, sanitize(name)))
                .collect();
            if exports.iter().any(|n| n.as_str() == "main") {
                write!(module_objects, "'{}': _Platform_module({{ {} }}, {}$main)", module_name, fields.join(", "), module_var)
            } else {
                write!(module_objects, "'{}': {{ {} }}", module_name, fields.join(", "))
            }
            .unwrap();
        }
    } else if let Some((module_name, exports)) = all_exports.last() {
        let module_var = mangle_module(module_name);
        // elm publishes a module as `{init: …}` — the program's initializer
        // sits directly on the module object. alm has `main` there besides
        // (a `main` need not be a program here: a test's is often a String),
        // so `_Platform_module` layers elm's `init` on top.
        if exports.iter().any(|n| n.as_str() == "main") {
            write!(
                module_objects,
                "'{}': _Platform_module({{ 'main': _Platform_wrap({}$main) }}, {}$main)",
                module_name, module_var, module_var
            )
        } else {
            write!(module_objects, "'{}': {{}}", module_name)
        }
        .unwrap();
    }
    // `.call(this)` makes `this` the CommonJS `module.exports` under node and
    // the global object in a browser, so — exactly as in elm's output — the
    // bundle publishes itself as `Elm` in whichever scope loaded it.
    write!(
        out,
        "\nvar Elm = {{ {} }};\n\
         _Platform_export(this, Elm);\n",
        module_objects
    )
    .unwrap();
}

/// Assemble a bundle from module chunks that were generated separately — the
/// incremental path, where most chunks come from the cache and never had an
/// AST in this process at all. Produces exactly what `gen_bundle` would have.
pub fn assemble(chunks: &[(Name, String, Vec<Name>)], dce: bool) -> String {
    let mut out = String::new();
    write_preamble(&mut out);
    let preamble_len = out.len();
    out.reserve(chunks.iter().map(|(_, javascript, _)| javascript.len()).sum::<usize>() + 4096);
    for (_, javascript, _) in chunks {
        out.push_str(javascript);
    }
    let exports: Vec<(Name, Vec<Name>)> =
        chunks.iter().map(|(name, _, e)| (name.clone(), e.clone())).collect();
    write_tail(&mut out, &exports);
    out.push_str("}).call(this);\n");
    if dce {
        tree_shake(&out, preamble_len, false).0
    } else {
        out
    }
}

/// One module's slice of the bundle, generated on its own so it can be cached
/// and concatenated later.
pub fn module_chunk(module: &can::Module) -> (String, Vec<Name>) {
    let mut gen = Generator {
        out: String::new(),
        module_name: None,
        temp_counter: 0,
        scalar_comparisons: HashSet::new(),
        cyclic_values: HashSet::new(),
        maps_on: false,
        sm: SourceMap::new(""),
        cur_line: 0,
        cur_col: 0,
        scanned: 0,
        src_idx: None,
        cursors: HashMap::new(),
        cursor_fn: None,
        pre: Vec::new(),
        hoist: false,
        depth: 0,
        fuse: combinators::Fuse::default(),
        paths: HashMap::new(),
    };
    let exports = gen.emit_module(module, None);
    (gen.out, exports)
}

/// elm's REPL print statement: render the value, then put the type after it —
/// on the same line if it fits in 80 columns, indented underneath if not.
fn repl_print(print: &ReplPrint) -> String {
    let value = format!("{}${}", mangle_module(&print.module), sanitize(&print.value));
    let ansi = if print.ansi { "true" } else { "false" };
    format!(
        "var _value = _Debug_toAnsiString({ansi}, {value});\n\
         var _type = {};\n\
         function _print(t) {{ console.log(_value + ({ansi} ? '\\x1b[90m' + t + '\\x1b[0m' : t)); }}\n\
         if (_value.length + 3 + _type.length >= 80 || _type.indexOf('\\n') >= 0) {{\n\
         \x20   _print('\\n    : ' + _type.split('\\n').join('\\n      '));\n\
         }} else {{\n\
         \x20   _print(' : ' + _type);\n\
         }}\n",
        js_string(&print.type_text)
    )
}

/// Dead-code elimination over the fully-assembled bundle.
///
/// Unlike elm, alm's standard library is a single hand-written kernel
/// (`runtime.js`) that we would otherwise emit verbatim into every bundle —
/// hundreds of stdlib functions the app never touches. This pass tree-shakes
/// them out.
///
/// The bundle is a flat sequence of top-level *units*. Most units are a single
/// definition beginning at column 0 with `var NAME` or `function NAME`, running
/// until the next such line — bodies are always indented, and neither the
/// hand-written runtime nor generated code has top-level IIFEs, multi-line
/// template strings, or block comments that could hide a column-0
/// `var`/`function`, so this split is exact.
///
/// The one multi-name unit is the cyclic-value force block emitted by
/// `recursive_group`: a column-0 `try { var $M$x = $M$cyclic$x(); ... } catch`.
/// Because `var` is function-scoped, those indented bindings are real top-level
/// definitions, so the whole `try` block is one unit that *defines* every
/// `var NAME` inside it and is kept if any of them is reachable.
///
/// We build a reference graph over units by scanning each unit's text for
/// identifier tokens, then keep only units reachable from `Elm`, the program's
/// single entry/export object. The effect runtime dispatches on Cmd/Sub
/// *variant tags* inside `_Platform_initialize` (reached transitively from `Elm`
/// via `_Platform_wrap`) and names every executor directly — there is no
/// string-keyed manager registry — so a textual reference graph is a sound
/// over-approximation: over-matching a name inside a comment or string only
/// keeps extra code, it never drops something live. Set `ALM_NO_DCE=1` to emit
/// the whole kernel.
/// Returns the shaken bundle and an old-line → new-line map (indexed by
/// pre-shake 0-based line number; `None` for a line in a dropped unit). Live
/// units are re-emitted with their columns unchanged and only line numbers
/// shifted — which lets a source map built against the pre-shake bundle be
/// remapped onto the shaken one.
///
/// The units of the generated modules, which start `generated_from` bytes in,
/// also have their calls to known functions made direct on the way out (see
/// `push_with_direct_calls`); `keep_columns` says a source map depends on where
/// things are in a line.
fn tree_shake(bundle: &str, generated_from: usize, keep_columns: bool) -> (String, Vec<Option<u32>>) {
    // The name bound by a column-0 `var NAME`/`function NAME`, if any.
    fn def_name(line: &str) -> Option<&str> {
        let rest = line
            .strip_prefix("var ")
            .or_else(|| line.strip_prefix("function "))?;
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '$'))
            .unwrap_or(rest.len());
        (end > 0).then(|| &rest[..end])
    }

    let lines: Vec<&str> = bundle.lines().collect();

    // Unit starts: column-0 `var`/`function` defs, and cyclic-value `try` blocks.
    let starts: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter_map(|(i, l)| (def_name(l).is_some() || *l == "try {").then_some(i))
        .collect();
    if starts.is_empty() {
        let identity = (0..lines.len() as u32).map(Some).collect();
        return (bundle.to_string(), identity);
    }
    let span = |k: usize| (starts[k], starts.get(k + 1).copied().unwrap_or(lines.len()));

    // The names each unit defines, and a name -> owning-unit map. A single-def
    // unit binds one name; a `try` block binds every function-scoped `var NAME`
    // inside it (found at any indentation).
    let mut name_to_unit: crate::data::fxhash::FxHashMap<&str, usize> = Default::default();
    for k in 0..starts.len() {
        let (s, e) = span(k);
        if let Some(n) = def_name(lines[s]) {
            name_to_unit.insert(n, k);
        } else {
            for line in &lines[s..e] {
                if let Some(n) = def_name(line.trim_start()) {
                    name_to_unit.insert(n, k);
                }
            }
        }
    }

    // Reference graph: which units each unit names in its body.
    let references = |k: usize| -> Vec<usize> {
        let mut found = Vec::new();
        let (s, e) = span(k);
        // Every identifier-shaped run of the unit's text, looked up as it
        // stands in the line: this loop reads the whole bundle on every
        // build, incremental ones included, so it copies nothing. An
        // identifier is ASCII, so its ends are always character boundaries.
        let mut last = usize::MAX;
        for line in &lines[s..e] {
            let bytes = line.as_bytes();
            let mut at = 0;
            while at < bytes.len() {
                let is_name = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'$';
                if !is_name(bytes[at]) {
                    at += 1;
                    continue;
                }
                let start = at;
                while at < bytes.len() && is_name(bytes[at]) {
                    at += 1;
                }
                if let Some(&t) = name_to_unit.get(&line[start..at]) {
                    // The same name twice running is the common repeat, and
                    // not worth a second edge.
                    if t != k && t != last {
                        found.push(t);
                        last = t;
                    }
                }
            }
        }
        found
    };
    // A unit's references depend on nothing but its own text, so a bundle big
    // enough to be worth the threads is read on several at once: runs of whole
    // units, each about the same number of lines, joined back in order.
    let threads = crate::project::job_threads(usize::MAX);
    let adj: Vec<Vec<usize>> = if threads > 1 && bundle.len() > (256 << 10) {
        let share = lines.len().div_ceil(threads);
        let mut runs: Vec<(usize, usize)> = Vec::new();
        let mut from = 0;
        while from < starts.len() {
            let limit = starts[from] + share;
            let mut to = from + 1;
            while to < starts.len() && starts[to] < limit {
                to += 1;
            }
            runs.push((from, to));
            from = to;
        }
        let references = &references;
        std::thread::scope(|scope| {
            let reading: Vec<_> = runs
                .iter()
                .map(|&(from, to)| scope.spawn(move || (from..to).map(references).collect::<Vec<_>>()))
                .collect();
            reading
                .into_iter()
                .flat_map(|run| run.join().expect("reading a run of the bundle"))
                .collect()
        })
    } else {
        (0..starts.len()).map(references).collect()
    };

    // Reachability from `Elm` — the object the bundle exports and the loader
    // boots from (`Elm.Main.main.init(...)`).
    let mut live = vec![false; starts.len()];
    let mut stack: Vec<usize> = Vec::new();
    if let Some(&root) = name_to_unit.get("Elm") {
        live[root] = true;
        stack.push(root);
    }
    while let Some(k) = stack.pop() {
        for &t in &adj[k] {
            if !live[t] {
                live[t] = true;
                stack.push(t);
            }
        }
    }

    // What each unit's name is bound to, where that is a function of several
    // arguments: `var NAME = F3(` says a call with three can go straight to it.
    let direct_calls = std::env::var_os("ALM_NO_DIRECT_CALLS").is_none();
    let mut arities: crate::data::fxhash::FxHashMap<&str, u32> = Default::default();
    if direct_calls {
        for (k, &start) in starts.iter().enumerate() {
            if let (true, Some((name, arity))) = (live[k], curried_def(lines[start])) {
                arities.insert(name, arity);
            }
        }
    }
    let generated_from_line = bundle.as_bytes()[..generated_from.min(bundle.len())]
        .iter()
        .filter(|&&b| b == b'\n')
        .count();

    // Re-emit prologue (before the first unit) + live units, in source order,
    // recording where each surviving old line lands.
    let mut out = String::with_capacity(bundle.len());
    let mut old_to_new: Vec<Option<u32>> = vec![None; lines.len()];
    let mut new_line: u32 = 0;
    for i in 0..starts[0] {
        old_to_new[i] = Some(new_line);
        out.push_str(lines[i]);
        out.push('\n');
        new_line += 1;
    }
    for k in 0..starts.len() {
        if !live[k] {
            continue;
        }
        let (s, e) = span(k);
        let rewrite = direct_calls && s >= generated_from_line;
        let own = def_name(lines[s]);
        for i in s..e {
            old_to_new[i] = Some(new_line);
            if rewrite {
                push_with_direct_calls(&mut out, lines[i], &arities, own, keep_columns);
            } else {
                out.push_str(lines[i]);
            }
            out.push('\n');
            new_line += 1;
        }
    }
    (out, old_to_new)
}

/// `var NAME = F<n>(` at the start of a line: the name and the arity.
fn curried_def(line: &str) -> Option<(&str, u32)> {
    let is_name = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '$';
    let rest = line.strip_prefix("var ")?;
    let end = rest.find(|c| !is_name(c))?;
    let (name, rest) = rest.split_at(end);
    let rest = rest.strip_prefix(" = F")?;
    let digits = rest.find(|c: char| !c.is_ascii_digit())?;
    let arity: u32 = rest[..digits].parse().ok()?;
    rest[digits..].starts_with('(').then_some((name, arity))
}

/// Appends `line` to `out`, with each `A<n>(NAME, …)` whose `NAME` is bound to
/// a function of exactly `n` arguments written as the call it stands for,
/// `NAME.f(…)`.
///
/// `A2(f, a, b)` asks `f` at run time how many arguments it takes and then
/// calls it — from one place for the whole program, so the engine sees every
/// function there is go through that one call and can neither predict it nor
/// inline what is called. Where the answer is known here, the call is made
/// where it is written, and the engine treats it like any other.
///
/// Not a function's calls to itself, though (`own` is the name the unit
/// defines). Those the engine would then inline, the function into itself, and
/// a recursion that is not a loop runs slower for it: 16 ms became 18.5 on
/// `compute-bench`'s textbook `map` and `filter`, by this route or by calling
/// the function expression by its own name.
///
/// This is text, so it reads what it must not touch: nothing inside a string
/// literal is a call, and at the sight of a comment the rest of the line is
/// left as it is. Generated modules have neither comments nor regular
/// expressions, and their strings do not run over a line; the runtime kernel,
/// which has all three, is not put through this.
fn push_with_direct_calls(
    out: &mut String,
    line: &str,
    arities: &crate::data::fxhash::FxHashMap<&str, u32>,
    own: Option<&str>,
    keep_columns: bool,
) {
    // This reads every byte of the bundle on every build, so the common case
    // — a byte that is none of the four that matter — is one table lookup.
    const QUOTE: u8 = 1;
    const SLASH: u8 = 2;
    const HELPER: u8 = 3;
    static CLASS: [u8; 256] = {
        let mut class = [0u8; 256];
        class[b'\'' as usize] = QUOTE;
        class[b'"' as usize] = QUOTE;
        class[b'`' as usize] = QUOTE;
        class[b'/' as usize] = SLASH;
        class[b'A' as usize] = HELPER;
        class
    };
    static IS_NAME: [bool; 256] = {
        let mut is_name = [false; 256];
        let mut b = 0;
        while b < 256 {
            is_name[b] = (b as u8).is_ascii_alphanumeric() || b as u8 == b'_' || b as u8 == b'$';
            b += 1;
        }
        is_name
    };
    let bytes = line.as_bytes();
    let (mut copied, mut at) = (0, 0);
    while at < bytes.len() {
        let class = CLASS[bytes[at] as usize];
        if class == 0 {
            at += 1;
            continue;
        }
        if class == QUOTE {
            let quote = bytes[at];
            at += 1;
            while at < bytes.len() && bytes[at] != quote {
                at += if bytes[at] == b'\\' { 2 } else { 1 };
            }
            at += 1;
            continue;
        }
        if class == SLASH {
            if matches!(bytes.get(at + 1), Some(b'/' | b'*')) {
                break;
            }
            at += 1;
            continue;
        }
        // An `A` that starts an identifier; `A<n>(NAME, ` is a call.
        let start = at;
        at += 1;
        if start > 0 && IS_NAME[bytes[start - 1] as usize] {
            continue;
        }
        let mut arity: u32 = 0;
        while at < bytes.len() && bytes[at].is_ascii_digit() && at - start <= 3 {
            arity = arity * 10 + (bytes[at] - b'0') as u32;
            at += 1;
        }
        if at == start + 1 || bytes.get(at) != Some(&b'(') {
            continue;
        }
        let name_start = at + 1;
        let mut name_end = name_start;
        while name_end < bytes.len() && IS_NAME[bytes[name_end] as usize] {
            name_end += 1;
        }
        let name = &line[name_start..name_end];
        if !bytes[name_end..].starts_with(b", ") || arities.get(name) != Some(&arity) || own == Some(name) {
            continue;
        }
        out.push_str(&line[copied..start]);
        out.push_str(name);
        out.push_str(".f(");
        copied = name_end + 2;
        at = copied;
        if keep_columns {
            // `NAME.f(` is two shorter than `A2(NAME, `.
            for _ in name.len() + 3..copied - start {
                out.push(' ');
            }
        }
    }
    out.push_str(&line[copied..]);
}

/// The generated expression for `expr` when it is a name already in scope, or a
/// field path rooted at one — `msg`, `model.shared`, `dialog.mode.tag`.
///
/// Reading such a path twice is free of consequence: Elm has no mutation, and its
/// records compile to plain objects, so a field read is a property load and
/// nothing else. That makes an alias to it pure noise. The point is the debugger —
/// a scope listing `model.shared` under its own path beats one listing `_v476`
/// with no clue what it holds — and every alias skipped is one less name to
/// resolve by hand.
///
/// Anything else (a call, an operator, a literal) returns `None`: it may be
/// expensive, or not a place at all, so it is computed once into a temp.
fn reusable_path(expr: &can::Expr) -> Option<String> {
    match &expr.value {
        can::Expr_::VarLocal(name) => Some(sanitize(name)),
        can::Expr_::Access(record, field) => {
            Some(format!("{}.{}", reusable_path(record)?, field.value))
        }
        _ => None,
    }
}

fn mangle_module(name: &Name) -> String {
    format!("${}", name.as_str().replace('.', "$"))
}

/// JavaScript reserved words that are legal Elm identifiers.
fn sanitize(name: &str) -> String {
    // Mirrors elm's list (Generate.JavaScript.Name.reservedWords). Includes the
    // strict-mode "future reserved words" (interface/implements/package/private/
    // protected/public) and the literals false/true/null — all legal lowercase
    // Elm identifiers but reserved in the strict-mode bundle we emit. elm mangles
    // these the same way: prefix with `_`.
    match name {
        "arguments" | "await" | "break" | "case" | "catch" | "class" | "const" | "continue"
        | "debugger" | "default" | "delete" | "do" | "else" | "enum" | "eval" | "export"
        | "extends" | "false" | "finally" | "for" | "function" | "if" | "implements" | "import"
        | "in" | "instanceof" | "interface" | "let" | "new" | "null" | "package" | "private"
        | "protected" | "public" | "return" | "static" | "super" | "switch" | "this" | "throw"
        | "true" | "try" | "typeof" | "var" | "void" | "while" | "with" | "yield" => {
            format!("_{}", name)
        }
        _ => name.to_string(),
    }
}

/// Generated code plus the source mappings inside it, as byte offsets into
/// `text` (rebased to absolute output positions when flushed). This lets the
/// expression emitters build strings compositionally while carrying each
/// (sub-)expression's source region along — turned into real mappings only when
/// a top-level definition's value is written to the output.
#[derive(Default)]
struct Mapped {
    text: String,
    maps: Vec<Mark>,
}

/// One source mapping inside a [`Mapped`]: a byte offset into its text, the Elm
/// region it came from, and what it was called there when that differs from the
/// generated name.
#[derive(Clone)]
struct Mark {
    off: usize,
    region: Region,
    name: Option<String>,
}

impl Mapped {
    fn raw(s: impl Into<String>) -> Mapped {
        Mapped {
            text: s.into(),
            maps: Vec::new(),
        }
    }
    fn push_str(&mut self, s: &str) {
        self.text.push_str(s);
    }
    /// Append `child`, rebasing its maps by the current text length.
    fn push(&mut self, child: Mapped) {
        let base = self.text.len();
        self.text.push_str(&child.text);
        self.maps
            .extend(child.maps.into_iter().map(|mut m| {
                m.off += base;
                m
            }));
    }
    /// Record that this whole piece starts at `region` (offset 0).
    fn mark(&mut self, region: Region) {
        self.maps.push(Mark { off: 0, region, name: None });
    }
    /// Like [`mark`](Self::mark), and additionally records what this token is
    /// called in the Elm source — for the tokens the compiler had to rename.
    fn mark_named(&mut self, region: Region, name: &str) {
        self.maps.push(Mark { off: 0, region, name: Some(name.to_string()) });
    }
    /// Like [`mark`], but takes priority at offset 0 over any inner mapping
    /// already there (stable sort + dedup keep the first-inserted). Used so a
    /// generated definition's start maps to the definition, not to its body's
    /// first sub-expression.
    fn lead(&mut self, region: Region) {
        self.maps.insert(0, Mark { off: 0, region, name: None });
    }
    /// [`lead`](Self::lead) carrying the definition's Elm name. A debugger reads
    /// the name at a function's start position to label the frame in a call
    /// stack, so this is what shows `update` there rather than `$Insight$update`.
    fn lead_named(&mut self, region: Region, name: &str) {
        self.maps.insert(0, Mark { off: 0, region, name: Some(name.to_string()) });
    }
}

struct Generator {
    out: String,
    /// The module whose declarations are being emitted; set before any
    /// definition is generated.
    module_name: Option<Name>,
    temp_counter: usize,
    /// The current module's `can::Module::scalar_comparisons`: the comparisons
    /// that may inline to native JS `<` etc. because their operands are scalar
    /// comparables (the common, hot case). Empty when the module was never
    /// type checked — then every comparison falls back to `_Utils_cmp`.
    scalar_comparisons: HashSet<Region>,
    /// Names of the *value* members of the cyclic top-level group currently
    /// being emitted. References to these are compiled to lazy thunk calls
    /// (`$Module$cyclic$x()`) because the value may not be initialized yet.
    /// Empty except while emitting the bodies of such a group.
    cyclic_values: HashSet<Name>,
    // --- source maps (inactive unless `maps_on`) ---
    maps_on: bool,
    sm: SourceMap,
    /// Lazy cursor over `out`: `(line, col)` reached and how far `out` has been
    /// scanned. Advanced on demand at each `map_here`, so ordinary emission
    /// stays untouched.
    cur_line: u32,
    cur_col: u32,
    scanned: usize,
    /// Source index of the module currently being emitted; `None` for a module
    /// with no retained source (mappings for its defs are skipped).
    src_idx: Option<u32>,
    /// The locals in scope that are held as a list cursor (see `list_cursor`)
    /// rather than in a JS variable of their own name.
    cursors: HashMap<Name, CursorVar>,
    /// The function being emitted, when some of its parameters are cursors.
    cursor_fn: Option<CursorFn>,
    /// Statements the expression being emitted needs run before the statement
    /// it is part of: a `case` or a `let` in the middle of an expression,
    /// which JavaScript has no expression for. See `lifted`.
    pre: Vec<Mapped>,
    /// Whether the expression being emitted may add to `pre`. Only the places
    /// that put `pre` in front of what they emit turn it on (`lifted`), so an
    /// expression emitted from anywhere else falls back to a function called
    /// where it is written.
    hoist: bool,
    /// How many functions deep the code being emitted is. At 0, the top of a
    /// module, a statement would declare its temporaries for the whole
    /// bundle, and nothing is hoisted.
    depth: usize,
    /// What `combinators` knows of the module being emitted.
    fuse: combinators::Fuse,
    /// The locals in scope that have no JS variable: each is read where it
    /// is in the value it was matched out of (`m.a`), a JS expression that
    /// can be read any number of times. See `case_expr`.
    paths: HashMap<Name, String>,
}

/// A local that holds a list, kept as a cursor: the chunk in the JS variable
/// `n` and the index into it in `o`.
#[derive(Clone)]
struct CursorVar {
    n: String,
    o: String,
    held: Held,
    /// `n` and `o` are variables made for this cursor, which nothing assigns
    /// again. A parameter's are assigned when the function loops.
    fixed: bool,
}

/// Where the list a cursor stands for is, for the uses that need it as a value.
#[derive(Clone)]
enum Held {
    /// Nowhere: it is built at the one place that uses it.
    Lazy,
    /// In this variable from its first use on.
    Memo(String),
    /// In this variable, built where the cursor was bound.
    Eager(String),
}

impl CursorVar {
    /// The JS expression for the list this cursor stands for.
    fn value(&self) -> String {
        match &self.held {
            Held::Lazy => format!("_List_at({}, {})", self.n, self.o),
            Held::Memo(v) => format!("({v} || ({v} = _List_at({}, {})))", self.n, self.o),
            Held::Eager(v) => v.clone(),
        }
    }
}

/// A function some of whose parameters are cursors.
struct CursorFn {
    own: list_cursor::Own,
    /// The JS name of the entry that takes the cursors, when there is one.
    worker: Option<String>,
}

/// What a `case` reads: its scrutinee, and the cursors already in JS variables
/// for the lists found inside it, each known by its path.
#[derive(Clone)]
struct Scrutinee {
    root: Root,
    known: Vec<(crate::decision::Path, (String, String))>,
}

#[derive(Clone)]
enum Root {
    /// A JS expression that can be read any number of times.
    Value(String),
    Cursor(CursorVar),
}

impl Scrutinee {
    fn value(js: &str) -> Scrutinee {
        Scrutinee { root: Root::Value(js.to_string()), known: Vec::new() }
    }

    /// Whether the list at `path` is held as a cursor, not as a list object.
    fn is_cursor(&self, path: &[crate::decision::Step]) -> bool {
        match path.last() {
            None => matches!(self.root, Root::Cursor(_)),
            Some(step) => *step == crate::decision::Step::Tail,
        }
    }
}

/// A parameter of a function compiled to a loop: what a call back to the top
/// assigns.
enum LoopParam {
    Plain(String),
    Cursor(String, String),
}

impl Generator {
    fn module_name(&self) -> &Name {
        self.module_name
            .as_ref()
            .expect("module context is set before emitting declarations")
    }

    fn global(&self, name: &Name) -> String {
        format!("{}${}", mangle_module(self.module_name()), sanitize(name))
    }

    /// The name of the lazy thunk for a cyclic value: `$Module$cyclic$name`.
    fn cyclic_global(&self, name: &Name) -> String {
        format!(
            "{}$cyclic${}",
            mangle_module(self.module_name()),
            sanitize(name)
        )
    }

    fn fresh_temp(&mut self) -> String {
        self.temp_counter += 1;
        format!("_v{}", self.temp_counter)
    }

    /// Gives the variables of a pattern their values, for `body`: `bindings`
    /// is each with where it is in the value matched, which is a variable or
    /// a field of one. Most are a `let`, written to `out`.
    ///
    /// A name the compiler made (`combinators`) is not: it is read where it
    /// is, and returned, to be given to `forget` after `body`. (Unless a
    /// function made in `body` reads it: that may be called when a loop has
    /// given the value's variable something else to hold.)
    fn name_parts(&mut self, bindings: Vec<(String, String)>, body: &can::Expr, out: &mut Mapped) -> Vec<Name> {
        let mut unnamed = Vec::new();
        for (name, path) in bindings {
            if hoist_enabled() && name.starts_with("$c") && !disturbs(body, &[name.as_str()], false) {
                let name = Name::from(name);
                self.paths.insert(name.clone(), path);
                unnamed.push(name);
            } else {
                out.push_str(&format!("let {} = {}; ", sanitize(&name), path));
            }
        }
        unnamed
    }

    fn forget(&mut self, unnamed: Vec<Name>) {
        for name in unnamed {
            self.paths.remove(&name);
        }
    }

    /// The JS for reading a local that is not held as a cursor.
    fn local(&self, name: &Name) -> String {
        match self.paths.get(name) {
            Some(path) => path.clone(),
            None => sanitize(name),
        }
    }

    /// A `case` as a JavaScript expression, `(m.$ === 'Just' ? m.a + 1 : 0)`:
    /// each pattern is what it asks of `root`, and each variable of a pattern
    /// is read where it is in `root`, with no variable of its own. `root` can
    /// be read any number of times, and the branches are `compact_branches`.
    ///
    /// The last branch is not asked for: the type checker has seen that one
    /// of them is taken.
    fn case_expr(&mut self, root: &str, branches: &[(can::Pattern, can::Expr)]) -> Mapped {
        // Only one branch is worked out: none puts a statement in front.
        let was = std::mem::replace(&mut self.hoist, false);
        let last = branches.len() - 1;
        let mut out = Mapped::default();
        for (i, (pattern, body)) in branches.iter().enumerate() {
            let mut tests = Vec::new();
            let mut bindings = Vec::new();
            pattern_tests(pattern, root, &mut tests, &mut bindings);
            if i < last {
                out.push_str(&format!("({} ? ", tests.join(" && ")));
            }
            let mut restore = Vec::new();
            for (name, path) in bindings {
                let name = Name::from(name);
                let path = self.paths.insert(name.clone(), path);
                let cursor = self.cursors.remove(&name);
                restore.push((name, path, cursor));
            }
            out.push(self.expr(body));
            for (name, path, cursor) in restore.into_iter().rev() {
                match path {
                    Some(path) => self.paths.insert(name.clone(), path),
                    None => self.paths.remove(&name),
                };
                if let Some(cursor) = cursor {
                    self.cursors.insert(name, cursor);
                }
            }
            if i < last {
                out.push_str(" : ");
            }
        }
        out.push_str(&")".repeat(last));
        self.hoist = was;
        out
    }

    /// `expr` for a place that statements can go in front of: the statements
    /// it needs run first, and the expression for its value after them. A
    /// `case` in the middle of it is such a statement, leaving its value in a
    /// variable, where it used to be a function made and called on the spot.
    fn lifted(&mut self, expr: &can::Expr) -> (Mapped, Mapped) {
        let outer = std::mem::take(&mut self.pre);
        let was = std::mem::replace(&mut self.hoist, self.depth > 0 && hoist_enabled());
        let value = self.expr(expr);
        self.hoist = was;
        let mut pre = Mapped::default();
        for statement in std::mem::replace(&mut self.pre, outer) {
            pre.push(statement);
        }
        (pre, value)
    }

    /// Whether `expr` is better emitted as statements that assign its value
    /// than as an expression: a `let`, a `case`, or an `if` with one inside.
    fn wants_block(&self, expr: &can::Expr) -> bool {
        self.depth > 0
            && hoist_enabled()
            && match &expr.value {
                can::Expr_::Let(..) => true,
                // (One that is an expression is, with at most a variable in
                // front for what it asks about: `case_expr`.)
                can::Expr_::Case(_, branches) => !compact_branches(branches),
                can::Expr_::If(..) => wants_stmts(expr),
                _ => false,
            }
    }

    /// The statements that leave the value of `expr` in `target`, a variable
    /// declared already. They are one statement, and what they declare is
    /// theirs alone.
    fn assigned(&mut self, expr: &can::Expr, target: &str) -> Mapped {
        let outer = std::mem::take(&mut self.pre);
        let was = std::mem::replace(&mut self.hoist, false);
        let tail = Tail::Assign { target: target.to_string(), exit: None };
        // A `let` declares names of the program's, which need a block of
        // their own. A `case` makes one, and an `if` has one for each branch.
        let braces = matches!(expr.value, can::Expr_::Let(..));
        let mut out = Mapped::raw(if braces { "{ " } else { "" });
        out.push(self.stmts(expr, &tail));
        if braces {
            out.push_str(" }");
        }
        self.hoist = was;
        self.pre = outer;
        out
    }

    /// `let name = expr; `, with the statements the expression needs.
    fn bind(&mut self, name: &str, expr: &can::Expr, out: &mut Mapped) {
        if self.wants_block(expr) {
            out.push_str(&format!("let {}; ", name));
            out.push(self.assigned(expr, name));
            out.push_str(" ");
        } else {
            let (pre, value) = self.lifted(expr);
            out.push(pre);
            out.push_str(&format!("let {} = ", name));
            out.push(value);
            out.push_str("; ");
        }
    }

    /// Expressions that are all worked out, in this order, where they are
    /// written. If one of them puts statements in front (`pre`), those run
    /// before any of the earlier ones would have, so an earlier one that does
    /// more than name a value is given a variable ahead of them: nothing is
    /// worked out in another order than it was written in.
    fn operands(&mut self, exprs: &[&can::Expr]) -> Vec<Mapped> {
        let mut out: Vec<Mapped> = Vec::with_capacity(exprs.len());
        let mut settled: Vec<bool> = Vec::with_capacity(exprs.len());
        for expr in exprs {
            let mark = self.pre.len();
            let value = self.expr(expr);
            if self.pre.len() > mark {
                let mut at = mark;
                for (earlier, settled) in out.iter_mut().zip(settled.iter_mut()) {
                    if *settled {
                        continue;
                    }
                    let temp = self.fresh_temp();
                    let mut statement = Mapped::raw(format!("let {} = ", temp));
                    statement.push(std::mem::replace(earlier, Mapped::raw(temp)));
                    statement.push_str("; ");
                    self.pre.insert(at, statement);
                    at += 1;
                    *settled = true;
                }
            }
            // (A variable of the compiler's own is one it never assigns again.)
            settled.push(self.inert(expr) || is_temp(&value.text));
            out.push(value);
        }
        out
    }

    /// An expression that does nothing when it is worked out but name a
    /// value: when that happens makes no difference to anything.
    fn inert(&self, expr: &can::Expr) -> bool {
        use can::Expr_::*;
        match &expr.value {
            VarLocal(_) | VarForeign(..) | VarCtor(..) | Chr(_) | Str(_) | Int(_) | Float(_)
            | Accessor(_) | Unit | Lambda(..) | Shader(_) => true,
            VarTopLevel(name) => !self.cyclic_values.contains(name),
            Access(record, _) => self.inert(record),
            List(items) => items.is_empty(),
            _ => false,
        }
    }

    /// Advance the lazy `(line, col)` cursor over any output appended since the
    /// last sync. Counts chars (≈ UTF-16 units for the BMP, which the source-map
    /// format wants) — an approximation on astral chars in string literals.
    fn sync_cursor(&mut self) {
        for ch in self.out[self.scanned..].chars() {
            if ch == '\n' {
                self.cur_line += 1;
                self.cur_col = 0;
            } else {
                self.cur_col += 1;
            }
        }
        self.scanned = self.out.len();
    }

    /// Append a [`Mapped`] to the output, recording each of its offset→region
    /// entries as an absolute mapping. A single left-to-right scan of the text
    /// advances the position, so this is O(text). No-op recording when maps are
    /// off or the module has no source (the text is still emitted).
    fn flush(&mut self, m: Mapped) {
        if !self.maps_on {
            self.out.push_str(&m.text);
            return;
        }
        let Some(src) = self.src_idx else {
            self.out.push_str(&m.text);
            return;
        };
        self.sync_cursor();
        let mut maps = m.maps;
        maps.sort_by_key(|mark| mark.off);
        let (mut line, mut col, mut pos) = (self.cur_line, self.cur_col, 0usize);
        for Mark { off, region, name } in maps {
            for ch in m.text[pos..off].chars() {
                if ch == '\n' {
                    line += 1;
                    col = 0;
                } else {
                    col += 1;
                }
            }
            pos = off;
            if let Some((src_line, src_col)) = region_start(&region) {
                match &name {
                    Some(name) => self.sm.add_named(line, col, src, src_line, src_col, name),
                    None => self.sm.add(line, col, src, src_line, src_col),
                }
            }
        }
        self.out.push_str(&m.text);
    }

    /// Emit one module and return the names it exports.
    ///
    /// `temp_counter` restarts here. It used to run on across the whole
    /// bundle, which made a module's `_v3` depend on how many temps every
    /// earlier module happened to need — so the same module generated
    /// different text in different builds and could not be cached. Temps are
    /// function-local, so restarting per module still never collides.
    fn emit_module(
        &mut self,
        module: &can::Module,
        src_idx: Option<u32>,
    ) -> Vec<Name> {
        self.module_name = Some(module.name.clone());
        self.scalar_comparisons = module.scalar_comparisons.clone();
        self.src_idx = src_idx;
        self.temp_counter = 0;
        self.fuse = combinators::Fuse::new(module);
        self.out.push_str("\n// MODULE ");
        self.out.push_str(module.name.as_str());
        self.out.push_str("\n\n");

        for union in &module.unions {
            self.union(union);
        }
        for port in &module.ports {
            self.port_decl(port);
        }

        let mut exports = Vec::new();
        for group in &module.decls {
            match group {
                can::DeclGroup::Value(def) => {
                    self.top_level_def(def);
                    exports.push(def.name.value.clone());
                }
                can::DeclGroup::Recursive(defs) => {
                    self.recursive_group(defs);
                    for def in defs {
                        exports.push(def.name.value.clone());
                    }
                }
            }
        }
        self.manager_decl(module);
        exports
    }

    // UNIONS

    fn union(&mut self, union: &can::Union) {
        let module_var = mangle_module(self.module_name());
        for ctor in &union.ctors {
            emit_ctor(&mut self.out, &module_var, ctor.name.as_str(), ctor.args.len());
        }
        self.out.push('\n');
    }

    // PORTS

    fn port_decl(&mut self, port: &can::PortDecl) {
        let var = self.global(&port.name);
        match &port.tipe {
            // Outgoing: `name : payload -> Cmd msg`
            can::Type::Lambda(payload, result)
                if matches!(&**result, can::Type::Type(_, n, _) if n.as_str() == "Cmd") =>
            {
                writeln!(
                    self.out,
                    "var {} = _Platform_outgoingPort('{}', {});",
                    var,
                    port.name,
                    js_converter(payload, PortDir::ToJs)
                )
                .unwrap();
            }
            // Incoming: `name : (payload -> msg) -> Sub msg`
            can::Type::Lambda(handler, result)
                if matches!(&**result, can::Type::Type(_, n, _) if n.as_str() == "Sub") =>
            {
                let payload = match &**handler {
                    can::Type::Lambda(payload, _) => js_converter(payload, PortDir::FromJs),
                    _ => "function (v) { return v; }".to_string(),
                };
                writeln!(
                    self.out,
                    "var {} = _Platform_incomingPort('{}', {});",
                    var, port.name, payload
                )
                .unwrap();
            }
            _ => {
                // The type checker enforces port shapes are one of the two
                // above; anything else would be an alm bug.
                writeln!(
                    self.out,
                    "var {} = function () {{ throw new Error('bad port {}'); }};",
                    var, port.name
                )
                .unwrap();
            }
        }
    }

    // EFFECT MANAGERS

    /// Emit the `command`/`subscription` leaf helpers and register the effect
    /// manager, mirroring elm's `generateManager`. `command`/`subscription`
    /// wrap a user value into a `_Platform_leaf(home)` bag; `createManager`
    /// stores the manager's `init`/`onEffects`/`onSelfMsg`/`cmdMap`/`subMap`.
    fn manager_decl(&mut self, module: &can::Module) {
        let Some(manager) = &module.manager else {
            return;
        };
        let home = module.name.as_str();
        let mv = mangle_module(&module.name);
        // A leaf names the manager's registration, which it has no other use
        // for: that is what keeps the registration in a bundle whose program
        // comes to the leaf (`tree_shake`), and to either of two.
        let leaf = |out: &mut String, kind: &str| {
            writeln!(out, "var {mv}${kind} = _Platform_leaf('{home}', {mv}$$manager);").unwrap();
        };
        // createManager(init, onEffects, onSelfMsg, cmdMap, subMap). A Sub-only
        // manager passes 0 for the absent cmdMap so the runtime's dispatch picks
        // the subs argument (matches elm's generateManagerHelp).
        let (args, leaves): (String, &[&str]) = match manager {
            can::Manager::Cmd(_) => {
                (format!("{mv}$init, {mv}$onEffects, {mv}$onSelfMsg, {mv}$cmdMap"), &["command"])
            }
            can::Manager::Sub(_) => {
                (format!("{mv}$init, {mv}$onEffects, {mv}$onSelfMsg, 0, {mv}$subMap"), &["subscription"])
            }
            can::Manager::Fx(_, _) => (
                format!("{mv}$init, {mv}$onEffects, {mv}$onSelfMsg, {mv}$cmdMap, {mv}$subMap"),
                &["command", "subscription"],
            ),
        };
        // A value name never starts with `$`, so no other global is called this.
        writeln!(
            self.out,
            "var {mv}$$manager = _Platform_effectManagers['{home}'] = _Platform_createManager({args});"
        )
        .unwrap();
        for kind in leaves {
            leaf(&mut self.out, kind);
        }
    }

    // DEFINITIONS

    fn top_level_def(&mut self, def: &can::Def) {
        // `Maybe.map` and its like as the `case` each is, where something
        // comes of it. (Not among values that are worked out as they are
        // first asked for: there, reading one is a call.)
        let fused = match self.cyclic_values.is_empty() {
            true => self.fuse.def(def, &self.scalar_comparisons),
            false => None,
        };
        let def = fused.as_ref().unwrap_or(def);
        let var = self.global(&def.name.value);
        // A value name never starts with `$`, so no other global is called this.
        let worker_name = format!("{}$$c", var);
        let (worker, mut value) = self.def_parts(def, SelfRef::TopLevel, &worker_name);
        if let Some(mut worker) = worker {
            worker.lead(def.name.region);
            write!(self.out, "var {} = ", worker_name).unwrap();
            self.flush(worker);
            self.out.push_str(";\n");
        }
        // The value's start maps to the definition; flush records that plus
        // every sub-expression mapping the body carries. Bytes are identical to
        // `writeln!("var {} = {};")`.
        value.lead(def.name.region);
        write!(self.out, "var {} = ", var).unwrap();
        // A program that takes flags carries the decoder for them: what it is
        // started with is a JavaScript value, and `init` takes an Elm one.
        let flags = match (def.name.value.as_str(), &def.annotation) {
            ("main", Some(can::Type::Type(_, name, args))) if name.as_str() == "Program" => {
                args.first().and_then(|flags| js_flags_decoder(flags, true))
            }
            _ => None,
        };
        if flags.is_some() {
            self.out.push_str("_Platform_flags(");
        }
        self.flush(value);
        if let Some(decoder) = flags {
            write!(self.out, ", {})", decoder).unwrap();
        }
        self.out.push_str(";\n");
    }

    /// Emit a group of mutually recursive top-level definitions.
    ///
    /// Function members never run at initialization, so they are emitted as
    /// ordinary `var f = function ...` bindings. Value members would run
    /// eagerly, so a legal cycle among them is broken exactly as Elm does:
    /// each value becomes a lazy thunk `function $M$cyclic$x() { return ...; }`
    /// whose references to sibling values are thunk calls; the values are then
    /// forced in order inside a `try`, and each thunk is replaced by one that
    /// returns the now-computed value (memoization). A genuine infinite
    /// recursion surfaces as the caught stack overflow.
    fn recursive_group(&mut self, defs: &[can::Def]) {
        let is_function = |def: &can::Def| {
            !def.args.is_empty() || matches!(def.body.value, can::Expr_::Lambda(..))
        };
        let values: Vec<&can::Def> = defs.iter().filter(|d| !is_function(d)).collect();

        // Purely mutually-recursive functions need no special handling: their
        // bodies are deferred, so emission order is irrelevant.
        if values.is_empty() {
            for def in defs {
                self.top_level_def(def);
            }
            return;
        }

        self.cyclic_values = values.iter().map(|d| d.name.value.clone()).collect();

        // Function members first: a value's thunk may call them while forcing.
        for def in defs {
            if is_function(def) {
                self.top_level_def(def);
            }
        }
        // Lazy thunks for the value members.
        for def in &values {
            let thunk = self.cyclic_global(&def.name.value);
            let mut body = self.expr(&def.body);
            body.lead(def.name.region);
            write!(self.out, "function {}() {{ return ", thunk).unwrap();
            self.flush(body);
            self.out.push_str("; }\n");
        }
        // Force the values in order, memoizing each thunk once computed.
        self.out.push_str("try {\n");
        for def in &values {
            let var = self.global(&def.name.value);
            let thunk = self.cyclic_global(&def.name.value);
            writeln!(self.out, "  var {} = {}();", var, thunk).unwrap();
            writeln!(self.out, "  {} = function () {{ return {}; }};", thunk, var).unwrap();
        }
        let names = values
            .iter()
            .map(|d| d.name.value.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let module = self.module_name().clone();
        writeln!(
            self.out,
            "}} catch ($) {{ throw new Error('Some top-level definitions from `{}` are causing infinite recursion: {}'); }}",
            module,
            names
        )
        .unwrap();

        self.cyclic_values.clear();
    }

    /// The JS expression for a definition: a function wrapper when it has
    /// arguments, otherwise its body. With it, when the function takes list
    /// cursors and calls itself with one from outside tail position, the entry
    /// that takes them, which the caller binds to `worker_name` first.
    fn def_parts(
        &mut self,
        def: &can::Def,
        self_ref: SelfRef,
        worker_name: &str,
    ) -> (Option<Mapped>, Mapped) {
        let named = Some((&def.name.value, self_ref, worker_name));
        if !def.args.is_empty() {
            return self.function_named(named, &def.args, &def.body);
        }
        // `f = \a b -> ...` still gets tail-call optimization.
        if let can::Expr_::Lambda(args, body) = &def.body.value {
            return self.function_named(named, args, body);
        }
        (None, self.expr(&def.body))
    }

    fn function(&mut self, args: &[can::Pattern], body: &can::Expr) -> Mapped {
        self.function_named(None, args, body).1
    }

    /// Generate a function. When `self_ref` is given and the body contains
    /// tail calls to itself, compile the recursion into a `while` loop —
    /// the port of Elm's TailDef optimization.
    ///
    /// A parameter the function walks down as a list (see `list_cursor`) is a
    /// cursor inside it, `xs$n` and `xs$o` for a parameter `xs`. If every call
    /// that steps it is a jump back to the top, the cursor is two locals of the
    /// one function. Otherwise the function is two: the first of the pair
    /// returned takes the cursors, and the second, the function everyone else
    /// calls, makes them from the lists it is given.
    fn function_named(
        &mut self,
        self_ref: Option<(&Name, SelfRef, &str)>,
        args: &[can::Pattern],
        body: &can::Expr,
    ) -> (Option<Mapped>, Mapped) {
        let arity = args.len();
        let is_tail_recursive = self_ref
            .as_ref()
            .is_some_and(|(name, self_ref, _)| has_self_tail_call(name, *self_ref, arity, body));
        // `x :: f rest` in tail position goes round the loop too, having put
        // `x` at the end of the list the loop is building.
        let modulo_cons = list_cursor::modulo_cons_enabled()
            && self_ref
                .as_ref()
                .is_some_and(|(name, self_ref, _)| has_cons_tail_call(name, *self_ref, arity, body));
        let plan = self_ref.as_ref().and_then(|(name, self_ref, _)| {
            list_cursor::plan(name, *self_ref, args, body, modulo_cons)
        });
        let has_worker = plan.as_ref().is_some_and(|plan| plan.worker);
        let looping = is_tail_recursive || modulo_cons;

        // A nested function sees the locals of this one as plain variables.
        let outer_cursors = std::mem::take(&mut self.cursors);
        let outer_fn = self.cursor_fn.take();
        if let (Some(plan), Some((name, self_ref, worker_name))) = (&plan, &self_ref) {
            self.cursor_fn = Some(CursorFn {
                own: list_cursor::Own {
                    name: (*name).clone(),
                    kind: *self_ref,
                    arity,
                    positions: plan.positions.clone(),
                    worker: plan.worker,
                    modulo_cons,
                },
                worker: plan.worker.then(|| worker_name.to_string()),
            });
        }

        // `outer` is what the function everyone calls takes, `params` what the
        // body is written against. They differ only when there is a worker.
        let mut outer = Vec::new();
        let mut params = Vec::new();
        let mut handed_on = Vec::new();
        let mut loop_params = Vec::new();
        let mut before_loop = String::new();
        let mut prelude = String::new();
        for (i, arg) in args.iter().enumerate() {
            match &arg.value {
                can::Pattern_::Var(name)
                    if plan.as_ref().is_some_and(|plan| plan.positions.contains(&i)) =>
                {
                    let js = sanitize(name);
                    let (n, o) = (format!("{}$n", js), format!("{}$o", js));
                    let own = self.cursor_fn.as_ref().map(|f| &f.own);
                    let uses = list_cursor::uses(name, body, true, own);
                    let held = if uses.captured {
                        write!(prelude, "let {} = _List_at({}, {}); ", js, n, o).unwrap();
                        Held::Eager(js.clone())
                    } else if uses.value >= 2 {
                        write!(prelude, "let {}$v; ", js).unwrap();
                        Held::Memo(format!("{}$v", js))
                    } else {
                        Held::Lazy
                    };
                    if has_worker {
                        outer.push(js.clone());
                        handed_on.push(format!("{js}, {js}.o"));
                        params.push(n.clone());
                        params.push(o.clone());
                    } else {
                        outer.push(n.clone());
                        params.push(n.clone());
                        write!(before_loop, "let {} = {}.o; ", o, n).unwrap();
                    }
                    loop_params.push(LoopParam::Cursor(n.clone(), o.clone()));
                    self.cursors
                        .insert(name.clone(), CursorVar { n, o, held, fixed: false });
                }
                // A function made inside a loop has to see the parameter as it
                // was on that turn, and a JS closure sees the variable, which the
                // loop assigns. So a parameter such a function uses is copied on
                // every turn into a variable of that turn's own — if the function
                // can still be called after the turn; one that a kernel calls
                // then and there never sees the assignment, and the copy is not
                // free (a context for every turn, and a loop the engine no
                // longer flattens: a fifth of the time of a loop of such calls).
                can::Pattern_::Var(name) if looping && list_cursor::outlives_turn(name, body) =>
                {
                    let js = sanitize(name);
                    let param = format!("{}$p", js);
                    write!(prelude, "let {} = {}; ", js, param).unwrap();
                    outer.push(param.clone());
                    handed_on.push(param.clone());
                    params.push(param.clone());
                    loop_params.push(LoopParam::Plain(param));
                }
                can::Pattern_::Var(name) => {
                    let js = sanitize(name);
                    outer.push(js.clone());
                    handed_on.push(js.clone());
                    params.push(js.clone());
                    loop_params.push(LoopParam::Plain(js));
                }
                _ => {
                    let temp = self.fresh_temp();
                    let mut bindings = Vec::new();
                    destructure(arg, &temp, &mut bindings);
                    for (name, path) in bindings {
                        write!(prelude, "let {} = {}; ", sanitize(&name), path).unwrap();
                    }
                    outer.push(temp.clone());
                    handed_on.push(temp.clone());
                    params.push(temp.clone());
                    loop_params.push(LoopParam::Plain(temp));
                }
            }
        }

        // Build the body as a Mapped so sub-expression positions survive.
        // Its statements are its own: nothing in it is hoisted out of it.
        let outer_pre = std::mem::take(&mut self.pre);
        let outer_hoist = std::mem::replace(&mut self.hoist, false);
        self.depth += 1;
        let mut body_js = Mapped::default();
        body_js.push_str(&before_loop);
        if looping {
            let (name, self_kind, _) = self_ref.unwrap();
            let onto = modulo_cons.then(|| self.fresh_temp());
            if let Some(onto) = &onto {
                body_js.push_str(&format!("let {} = []; ", onto));
            }
            let tail = Tail::Loop {
                name: name.clone(),
                self_kind,
                params: loop_params,
                onto,
            };
            body_js.push_str("while (true) { ");
            body_js.push_str(&prelude);
            body_js.push(self.stmts(body, &tail));
            body_js.push_str(" }");
        } else {
            body_js.push_str(&prelude);
            body_js.push(self.stmts(body, &Tail::Return));
        }
        self.depth -= 1;
        self.hoist = outer_hoist;
        self.pre = outer_pre;
        self.cursors = outer_cursors;
        self.cursor_fn = outer_fn;

        // Give the function expression a name, so a stack frame says what it is
        // rather than `(anonymous)`. A multi-argument definition is emitted as
        // `F2(function …)`, where the function is an argument and there is no
        // assignment for the engine to infer a name from — every frame in an Elm
        // call stack came out anonymous because of it. That matters beyond the
        // debugger: it is what a production stack trace reports too.
        //
        // The plain Elm name is safe *for a top-level definition only*. A named
        // function expression binds its own name inside itself, and a top-level
        // body refers to itself through the mangled `$Module$name`, which this
        // cannot capture. A `let`-bound function refers to itself by exactly this
        // name, so naming that one would shadow the curried binding with the raw
        // function and break its arity — those stay anonymous.
        let name = match self_ref {
            Some((name, SelfRef::TopLevel, _)) => format!("{} ", sanitize(name)),
            _ => String::new(),
        };
        let curried = |inner: Mapped| {
            if arity == 1 {
                inner
            } else {
                let mut wrapped = Mapped::raw(format!("F{}(", arity));
                wrapped.push(inner);
                wrapped.push_str(")");
                wrapped
            }
        };
        let mut inner = Mapped::raw(format!("function {}({}) {{ ", name, params.join(", ")));
        inner.push(body_js);
        inner.push_str(" }");
        if !has_worker {
            return (None, curried(inner));
        }
        let worker_name = self_ref.unwrap().2;
        let entry = Mapped::raw(format!(
            "function {}({}) {{ return {}({}); }}",
            name,
            outer.join(", "),
            worker_name,
            handed_on.join(", ")
        ));
        (Some(inner), curried(entry))
    }

    // STATEMENTS — function bodies are statements so that `if`, `case`,
    // and `let` in tail position produce plain returns (and tail recursion
    // can `continue` the surrounding loop).

    fn stmts(&mut self, expr: &can::Expr, tail: &Tail) -> Mapped {
        use can::Expr_::*;
        match &expr.value {
            If(branches, otherwise) => {
                let mut out = Mapped::default();
                let mut open = 0;
                for (i, (condition, branch)) in branches.iter().enumerate() {
                    let (pre, condition) = self.lifted(condition);
                    // What a later condition needs run first runs only if the
                    // conditions before it were false: inside their `else`.
                    if i > 0 && !pre.text.is_empty() {
                        out.push_str("{ ");
                        open += 1;
                    }
                    out.push(pre);
                    out.push_str("if (");
                    out.push(condition);
                    out.push_str(") { ");
                    out.push(self.stmts(branch, tail));
                    out.push_str(" } else ");
                }
                out.push_str("{ ");
                out.push(self.stmts(otherwise, tail));
                out.push_str(" }");
                out.push_str(&" }".repeat(open));
                out
            }
            Let(decls, body) => {
                let mut out = Mapped::default();
                for decl in decls {
                    self.let_decl_stmts(decl, &mut out);
                }
                out.push(self.stmts(body, tail));
                out
            }
            // A `case` whose branches assign: each one leaves by a `break`
            // out of the whole of it, since what follows a branch in the
            // JavaScript may be another branch. Not when the `case` is `if`s
            // and nothing else: there a branch is followed by nothing.
            Case(_, branches)
                if matches!(tail, Tail::Assign { exit: None, .. }) && !only_ifs(branches) =>
            {
                let Tail::Assign { target, .. } = tail else { unreachable!() };
                let label = self.fresh_temp();
                let inner = Tail::Assign { target: target.clone(), exit: Some(label.clone()) };
                let mut out = Mapped::raw(format!("{}: {{ ", label));
                out.push(self.stmts(expr, &inner));
                out.push_str(" }");
                out
            }
            Case(scrutinee, branches) => {
                // A `case` on something already reachable by name reads it where
                // it stands rather than aliasing it to a temp first. Elm has no
                // mutation and its records are plain objects with no accessors, so
                // re-reading the path is free and cannot observe anything
                // different — and it keeps the name you wrote in the debugger,
                // instead of filling the scope with `_v476` for something already
                // called `msg`, or `model.shared`.
                if case_opt_enabled() {
                    let held = match &scrutinee.value {
                        VarLocal(name) => self.cursors.get(name).cloned(),
                        _ => None,
                    };
                    if let Some(cursor) = held {
                        let patterns: Vec<can::Pattern> =
                            branches.iter().map(|(p, _)| p.clone()).collect();
                        if let Some(tree) = crate::decision::compile(&patterns) {
                            let read = Scrutinee { root: Root::Cursor(cursor), known: Vec::new() };
                            return self.emit_decision(&tree, &read, branches, tail);
                        }
                    }
                }
                let (temp, mut out) = match self.reusable_path(scrutinee) {
                    Some(path) => (path, Mapped::default()),
                    None => {
                        let temp = self.fresh_temp();
                        let mut out = Mapped::default();
                        self.bind(&temp, scrutinee, &mut out);
                        (temp, out)
                    }
                };
                // `ALM_NO_CASE_OPT=1` forces the plain sequential if-chain
                // (jump tables + decision trees off) — a safety switch and the
                // baseline for benchmarking the optimization.
                if case_opt_enabled() {
                    if let Some(sw) = self.case_switch(&temp, branches, tail) {
                        out.push(sw);
                        return out;
                    }
                    let patterns: Vec<can::Pattern> =
                        branches.iter().map(|(p, _)| p.clone()).collect();
                    if let Some(tree) = crate::decision::compile(&patterns) {
                        out.push(self.emit_decision(&tree, &Scrutinee::value(&temp), branches, tail));
                        return out;
                    }
                }
                for (pattern, branch) in branches {
                    let mut tests = Vec::new();
                    let mut bindings = Vec::new();
                    pattern_tests(pattern, &temp, &mut tests, &mut bindings);
                    let mut body = Mapped::default();
                    let unnamed = self.name_parts(bindings, branch, &mut body);
                    body.push(self.stmts(branch, tail));
                    self.forget(unnamed);
                    // (A lone branch is the one taken, whatever it asks: the
                    // source cannot have one that asks anything, and
                    // `combinators` leaves one where it has seen which
                    // constructor the value is.)
                    if tests.is_empty() || branches.len() == 1 {
                        out.push(body);
                        return out;
                    }
                    out.push_str(&format!("if ({}) {{ ", tests.join(" && ")));
                    out.push(body);
                    out.push_str(" } ");
                }
                out.push_str(
                    "throw new Error('Missing case branch (compiler bug: exhaustiveness checking should have caught this)');",
                );
                out
            }
            Call(func, call_args) => {
                if let Tail::Loop { name, self_kind, params, .. } = tail {
                    if is_self_ref(func, name, *self_kind) && call_args.len() == params.len() {
                        return self.jump(call_args, params);
                    }
                }
                self.give_back(expr, tail)
            }
            // `a || f x`, with the call the function calling itself: if `a`
            // settles it there is the answer, and otherwise what is left is
            // the call, a jump. Likewise `&&`.
            Binop(op, _, _, left, right)
                if matches!(op.as_str(), "||" | "&&")
                    && matches!(tail, Tail::Loop { name, self_kind, params, .. }
                        if has_self_tail_call(name, *self_kind, params.len(), right)) =>
            {
                let (mut out, left) = self.lifted(left);
                out.push_str("if (");
                out.push(left);
                if op.as_str() == "||" {
                    out.push_str(") { return true; } else { ");
                    out.push(self.stmts(right, tail));
                    out.push_str(" }");
                } else {
                    out.push_str(") { ");
                    out.push(self.stmts(right, tail));
                    out.push_str(" } else { return false; }");
                }
                out
            }
            Binop(..) => {
                if let Tail::Loop { name, self_kind, params, onto: Some(onto) } = tail {
                    let found =
                        list_cursor::cons_onto_self(expr, name, *self_kind, params.len());
                    if let Some((heads, call_args)) = found {
                        // The elements go on the end of the list being built,
                        // in the order they would have been worked out in.
                        let outer = std::mem::take(&mut self.pre);
                        let was = std::mem::replace(&mut self.hoist, self.depth > 0 && hoist_enabled());
                        let heads = self.operands(&heads);
                        self.hoist = was;
                        let mut out = Mapped::default();
                        for statement in std::mem::replace(&mut self.pre, outer) {
                            out.push(statement);
                        }
                        out.push_str(&format!("{}.push(", onto));
                        for (i, head) in heads.into_iter().enumerate() {
                            if i > 0 {
                                out.push_str(", ");
                            }
                            out.push(head);
                        }
                        out.push_str("); ");
                        out.push(self.jump(call_args, params));
                        return out;
                    }
                }
                self.give_back(expr, tail)
            }
            _ => self.give_back(expr, tail),
        }
    }

    /// The statement that ends a function with the value of `expr`. In a
    /// function that has been building a list on its way round the loop (see
    /// `cons_onto_self`), that list goes in front of it.
    fn give_back(&mut self, expr: &can::Expr, tail: &Tail) -> Mapped {
        let (mut out, value) = self.lifted(expr);
        match tail {
            // The value goes to a variable, and if a `case` is being left,
            // out of it.
            Tail::Assign { target, exit } => {
                out.push_str(&format!("{} = ", target));
                out.push(value);
                out.push_str(";");
                if let Some(label) = exit {
                    out.push_str(&format!(" break {};", label));
                }
                return out;
            }
            Tail::Loop { onto: Some(onto), .. } => {
                out.push_str(&format!("return _List_fromArrayOnto({}, ", onto));
                out.push(value);
                out.push_str(")");
            }
            _ => {
                out.push_str("return ");
                out.push(value);
            }
        }
        out.push_str(";");
        out
    }

    /// A call the function makes to itself from tail position, as a jump back
    /// to the top of its loop: the parameters assigned, then `continue`.
    fn jump(&mut self, call_args: &[can::Expr], params: &[LoopParam]) -> Mapped {
        // Compute all new arguments before reassigning.
        let mut out = Mapped::default();
        let mut assign = String::new();
        let is_param = |js: &str| {
            params.iter().any(|p| match p {
                LoopParam::Plain(p) => p == js,
                LoopParam::Cursor(n, o) => n == js || o == js,
            })
        };
        for (arg, param) in call_args.iter().zip(params) {
            let held = match &arg.value {
                can::Expr_::VarLocal(local) => self.cursors.get(local).cloned(),
                _ => None,
            };
            match (param, held) {
                // The temps are here so that assigning one parameter
                // cannot disturb an argument still to be read. Only
                // parameters are ever assigned, so an argument that is
                // some other local is already safe to read in place —
                // and one fewer `_v` in the loop's scope.
                (LoopParam::Plain(param), None) => {
                    // (A local read out of another value has no variable of
                    // its own, and that value may be a parameter assigned
                    // here: it is worked out first, like any expression.)
                    let variable = match &arg.value {
                        can::Expr_::VarLocal(local) if !self.paths.contains_key(local) => Some(local),
                        _ => None,
                    };
                    if let Some(local) = variable {
                        let local = sanitize(local);
                        // The parameter handed on as it is.
                        if local == *param {
                            continue;
                        }
                        if !is_param(&local) {
                            write!(assign, "{} = {}; ", param, local).unwrap();
                            continue;
                        }
                    }
                    let temp = self.fresh_temp();
                    self.bind(&temp, arg, &mut out);
                    write!(assign, "{} = {}; ", param, temp).unwrap();
                }
                (LoopParam::Plain(param), Some(_)) => {
                    let temp = self.fresh_temp();
                    self.bind(&temp, arg, &mut out);
                    write!(assign, "{} = {}; ", param, temp).unwrap();
                }
                // The cursor the parameter already is.
                (LoopParam::Cursor(n, o), Some(held))
                    if held.n == *n && held.o == *o => {}
                (LoopParam::Cursor(n, o), Some(held)) if held.fixed => {
                    write!(assign, "{} = {}; {} = {}; ", n, held.n, o, held.o)
                        .unwrap();
                }
                (LoopParam::Cursor(n, o), Some(held)) => {
                    let (tn, to) = (self.fresh_temp(), self.fresh_temp());
                    out.push_str(&format!(
                        "let {} = {}, {} = {}; ",
                        tn, held.n, to, held.o
                    ));
                    write!(assign, "{} = {}; {} = {}; ", n, tn, o, to).unwrap();
                }
                // A list from anywhere else: its cursor is itself
                // and the index it starts at.
                (LoopParam::Cursor(n, o), None) => {
                    let temp = self.fresh_temp();
                    self.bind(&temp, arg, &mut out);
                    write!(assign, "{} = {}; {} = {}.o; ", n, temp, o, temp)
                        .unwrap();
                }
            }
        }
        out.push_str(&assign);
        out.push_str("continue;");
        out
    }

    /// Compile a `case` as a `switch` when every branch dispatches on one shared
    /// discriminant — a constructor tag or an int/string/char literal — with an
    /// optional trailing catch-all. This gives V8 a jump table instead of a
    /// linear `if`/`else if` chain. Returns `None` (fall back to the chain) for
    /// anything else: mixed discriminant kinds, refutable sub-patterns, repeated
    /// labels, a non-final catch-all, or fewer than two discriminant branches.
    /// The scrutinee is already evaluated into `temp`.
    fn case_switch(
        &mut self,
        temp: &str,
        branches: &[(can::Pattern, can::Expr)],
        tail: &Tail,
    ) -> Option<Mapped> {
        // Which kind of discriminant (all branches must agree), and the label +
        // branch for each, plus at most one trailing catch-all.
        #[derive(PartialEq)]
        enum Kind {
            Ctor,
            Int,
            Str,
            Chr,
        }
        let kind_of = |d: &Disc| match d {
            Disc::Ctor(_) => Kind::Ctor,
            Disc::Int(_) => Kind::Int,
            Disc::Str(_) => Kind::Str,
            Disc::Chr(_) => Kind::Chr,
        };
        let label_of = |d: &Disc| match d {
            Disc::Ctor(n) => format!("'{}'", n),
            Disc::Int(n) => n.to_string(),
            Disc::Str(s) => js_string(s),
            Disc::Chr(c) => js_string(&c.to_string()),
        };

        let mut kind: Option<Kind> = None;
        let mut labels: Vec<String> = Vec::new();
        let mut cases: Vec<(String, &can::Pattern, &can::Expr)> = Vec::new();
        let mut catch_all: Option<(&can::Pattern, &can::Expr)> = None;
        for (i, (pattern, branch)) in branches.iter().enumerate() {
            if catch_all.is_some() {
                // A catch-all must be the last branch; anything after it means
                // this is not a clean switch (and later branches are dead).
                return None;
            }
            if let Some(disc) = top_discriminant(pattern) {
                let k = kind_of(&disc);
                match &kind {
                    Some(existing) if *existing != k => return None,
                    _ => kind = Some(k),
                }
                let label = label_of(&disc);
                if labels.contains(&label) {
                    return None; // repeated label — needs fall-through handling
                }
                labels.push(label.clone());
                cases.push((label, pattern, branch));
            } else if is_irrefutable(pattern) {
                catch_all = Some((pattern, branch));
            } else {
                let _ = i;
                return None; // a refutable non-discriminant pattern
            }
        }
        if cases.len() < 2 {
            return None;
        }
        let kind = kind?;
        // Every constructor of the type has a branch: the last one is what is
        // left when the others have been asked for, and is not asked for.
        let all_there = catch_all.is_none()
            && matches!(
                &cases[0].1.value,
                can::Pattern_::Ctor(_, _, ctor, _) if ctor.num_ctors as usize == cases.len()
            );
        let last = if all_there { cases.pop() } else { None };

        // `switch` on the discriminant expression.
        let disc_expr = match kind {
            Kind::Ctor => format!("{}.$", temp),
            Kind::Int | Kind::Str => temp.to_string(),
            Kind::Chr => format!("{}.s", temp),
        };
        // One question with two answers is an `if`.
        let two = cases.len() == 1 && last.is_some();
        let mut out = match two {
            true => Mapped::default(),
            false => Mapped::raw(format!("switch ({}) {{ ", disc_expr)),
        };
        for (label, pattern, branch) in cases {
            match two {
                true => out.push_str(&format!("if ({} === {}) {{ ", disc_expr, label)),
                false => out.push_str(&format!("case {}: {{ ", label)),
            }
            let mut tests = Vec::new();
            let mut bindings = Vec::new();
            pattern_tests(pattern, temp, &mut tests, &mut bindings);
            let unnamed = self.name_parts(bindings, branch, &mut out);
            // Bodies are in tail position, so they end in `return`/`continue`;
            // no `break` is needed and cases never fall through.
            out.push(self.stmts(branch, tail));
            self.forget(unnamed);
            out.push_str(" } ");
        }
        out.push_str(if two { "else { " } else { "default: { " });
        match catch_all.or(last.map(|(_, pattern, branch)| (pattern, branch))) {
            Some((pattern, branch)) => {
                let mut tests = Vec::new();
                let mut bindings = Vec::new();
                pattern_tests(pattern, temp, &mut tests, &mut bindings);
                let unnamed = self.name_parts(bindings, branch, &mut out);
                out.push(self.stmts(branch, tail));
                self.forget(unnamed);
            }
            None => out.push_str(
                "throw new Error('Missing case branch (compiler bug: exhaustiveness checking should have caught this)');",
            ),
        }
        out.push_str(if two { " }" } else { " } }" });
        Some(out)
    }

    /// Emit a decision tree (see `crate::decision`). A branch reachable from
    /// several leaves is emitted once as a shared *join point*: a labeled block
    /// whose body sits just after it, entered by `break` from each of those
    /// leaves. (A branch's variables bind to the same paths at every leaf, so the
    /// shared body is identical.) Branches reached from a single leaf inline.
    fn emit_decision(
        &mut self,
        tree: &crate::decision::Tree,
        read: &Scrutinee,
        branches: &[(can::Pattern, can::Expr)],
        tail: &Tail,
    ) -> Mapped {
        let counts = crate::decision::leaf_counts(tree, branches.len());
        let shared: Vec<usize> = (0..branches.len()).filter(|&b| counts[b] > 1).collect();
        if shared.is_empty() {
            return self.emit_dtree(tree, read, branches, tail, &std::collections::HashMap::new());
        }
        // A label per shared branch, plus its (identical) leaf bindings.
        let mut labels: std::collections::HashMap<usize, String> = std::collections::HashMap::new();
        let mut binds: std::collections::HashMap<usize, Vec<(crate::data::Name, crate::decision::Path)>> =
            std::collections::HashMap::new();
        for &b in &shared {
            labels.insert(b, self.fresh_temp());
            binds.insert(b, first_leaf_binds(tree, b).unwrap_or_default());
        }
        // Nested labeled blocks: shared[0] innermost (wraps the decider), each
        // shared branch's body placed just after its block's `}`.
        let mut out = Mapped::default();
        for &b in shared.iter().rev() {
            out.push_str(&format!("{}: {{ ", labels[&b]));
        }
        out.push(self.emit_dtree(tree, read, branches, tail, &labels));
        for &b in &shared {
            out.push_str(" } "); // close this branch's block; its body follows
            // Out here nothing the tree worked out on its way down is in scope.
            let mut read = read.clone();
            out.push(self.leaf(&binds[&b], &mut read, &branches[b].1, tail));
        }
        out
    }

    /// The end of a path through a decision tree: the branch's variables bound
    /// to their places in the scrutinee, then the branch.
    ///
    /// A variable bound to the tail of a list is where a cursor pays. If the
    /// branch only matches on it or passes it back to the function being
    /// emitted, it is never made into a list at all.
    fn leaf(
        &mut self,
        binds: &[(Name, crate::decision::Path)],
        read: &mut Scrutinee,
        body: &can::Expr,
        tail: &Tail,
    ) -> Mapped {
        let mut out = Mapped::default();
        let mut restore: Vec<(Name, Option<CursorVar>)> = Vec::new();
        let mut unnamed: Vec<Name> = Vec::new();
        for (name, path) in binds {
            let js = sanitize(name);
            if !list_cursor::enabled() {
                let Root::Value(root) = &read.root else { unreachable!("no cursors when off") };
                out.push_str(&format!("let {} = {}; ", js, path_expr(root, path)));
                continue;
            }
            // Whatever this name meant in a branch emitted earlier, it does not here.
            restore.push((name.clone(), self.cursors.remove(name)));
            if !read.is_cursor(path) {
                let value = self.value_at(read, path, &mut out);
                // A name the compiler made (`combinators`) for a part of
                // the value: the part is read where it is. (Not by a function
                // made here, which may be called when a loop has given the
                // value's variable something else to hold.)
                let fields = path.iter().all(|step| {
                    use crate::decision::Step;
                    matches!(step, Step::Arg(_) | Step::Elem(_) | Step::Field(_))
                });
                if hoist_enabled()
                    && name.as_str().starts_with("$c")
                    && fields
                    && matches!(read.root, Root::Value(_))
                    && !disturbs(body, &[name.as_str()], false)
                {
                    unnamed.push(name.clone());
                    self.paths.insert(name.clone(), value);
                    continue;
                }
                out.push_str(&format!("let {} = {}; ", js, value));
                continue;
            }
            let own = self.cursor_fn.as_ref().map(|f| &f.own);
            let uses = list_cursor::uses(name, body, matches!(tail, Tail::Loop { .. }), own);
            if uses.cursor == 0 {
                // Wanted as a list and nothing else: one call makes it.
                let known = path.is_empty() || read.known.iter().any(|(p, _)| p == path);
                let value = if known {
                    self.value_at(read, path, &mut out)
                } else {
                    let before = &path[..path.len() - 1];
                    let stepped = read.is_cursor(before)
                        || read.known.iter().any(|(p, _)| p.as_slice() == before);
                    if stepped {
                        let (n, o) = self.cursor_at(read, before, &mut out);
                        format!("_List_tailAt({}, {})", n, o)
                    } else {
                        format!("_List_tail({})", self.value_at(read, before, &mut out))
                    }
                };
                out.push_str(&format!("let {} = {}; ", js, value));
                continue;
            }
            let fixed = match (&read.root, path.is_empty()) {
                (Root::Cursor(root), true) => root.fixed,
                _ => true,
            };
            let held = if uses.captured {
                let value = self.value_at(read, path, &mut out);
                out.push_str(&format!("let {} = {}; ", js, value));
                Held::Eager(js)
            } else if uses.value >= 2 {
                out.push_str(&format!("let {}$v; ", js));
                Held::Memo(format!("{}$v", js))
            } else {
                Held::Lazy
            };
            let (n, o) = self.cursor_at(read, path, &mut out);
            self.cursors.insert(name.clone(), CursorVar { n, o, held, fixed });
        }
        out.push(self.stmts(body, tail));
        for name in unnamed {
            self.paths.remove(&name);
        }
        for (name, was) in restore.into_iter().rev() {
            match was {
                Some(cursor) => self.cursors.insert(name, cursor),
                None => self.cursors.remove(&name),
            };
        }
        out
    }

    /// The cursor for the list at `path`, which the tests so far have shown is
    /// there to be read. The statements that work it out, if it is not already
    /// in two variables, go to `out`.
    fn cursor_at(
        &mut self,
        read: &mut Scrutinee,
        path: &[crate::decision::Step],
        out: &mut Mapped,
    ) -> (String, String) {
        use crate::decision::Step;
        let Some((last, before)) = path.split_last() else {
            return match &read.root {
                Root::Cursor(cursor) => (cursor.n.clone(), cursor.o.clone()),
                Root::Value(root) => (root.clone(), format!("{}.o", root)),
            };
        };
        if let Some((_, cursor)) = read.known.iter().find(|(p, _)| p == path) {
            return cursor.clone();
        }
        let cursor = if *last == Step::Tail {
            // One step on: the next index, or the start of the next chunk.
            let (from, at) = self.cursor_at(read, before, out);
            let n = self.fresh_temp();
            let o = format!("{}$o", n);
            out.push_str(&format!(
                "let {n} = {from}, {o} = {at} + 1; if ({o} === {n}.d.length) {{ {n} = {n}.b; {o} = {n}.o; }} "
            ));
            (n, o)
        } else {
            // A list that is an element or a field of something.
            let value = self.value_at(read, path, out);
            let n = self.fresh_temp();
            out.push_str(&format!("let {} = {}; ", n, value));
            let o = format!("{}.o", n);
            (n, o)
        };
        read.known.push((path.to_vec(), cursor.clone()));
        cursor
    }

    /// A JS expression for the value at `path`.
    fn value_at(
        &mut self,
        read: &mut Scrutinee,
        path: &[crate::decision::Step],
        out: &mut Mapped,
    ) -> String {
        use crate::decision::Step;
        let Some((last, before)) = path.split_last() else {
            return match &read.root {
                Root::Cursor(cursor) => cursor.value(),
                Root::Value(root) => root.clone(),
            };
        };
        match last {
            // Constructor args and tuple elements are both `.a`/`.b`/... slots.
            Step::Arg(i) | Step::Elem(i) => {
                format!("{}.{}", self.value_at(read, before, out), field_name(*i as usize))
            }
            Step::Field(f) => format!("{}.{}", self.value_at(read, before, out), f),
            Step::Head => {
                let (n, o) = self.cursor_at(read, before, out);
                format!("{}.d[{}]", n, o)
            }
            Step::Tail => {
                let (n, o) = self.cursor_at(read, path, out);
                format!("_List_at({}, {})", n, o)
            }
        }
    }

    /// Recursive decision-tree walker. `labels` maps a shared branch to the block
    /// it jumps to (via `break`); a leaf whose branch is not in `labels` inlines.
    fn emit_dtree(
        &mut self,
        tree: &crate::decision::Tree,
        read: &Scrutinee,
        branches: &[(can::Pattern, can::Expr)],
        tail: &Tail,
        labels: &std::collections::HashMap<usize, String>,
    ) -> Mapped {
        use crate::decision::{Test, Tree};
        match tree {
            Tree::Leaf { branch, binds } => {
                if let Some(label) = labels.get(branch) {
                    // Shared: jump to the join point (bindings + body live there).
                    return Mapped::raw(format!("break {};", label));
                }
                self.leaf(binds, &mut read.clone(), &branches[*branch].1, tail)
            }
            Tree::Fail => Mapped::raw(
                "throw new Error('Missing case branch (compiler bug: exhaustiveness checking should have caught this)');",
            ),
            Tree::Switch { path, edges, default } => {
                // What is worked out here is in scope for everything below.
                let mut read = read.clone();
                let read = &mut read;
                let mut out = Mapped::default();
                let of_list = matches!(edges.first(), Some((Test::Cons | Test::Nil, _)));
                // Bind the tested sub-value to a temp — unless it is the
                // scrutinee itself (empty path), already in `root`.
                let d = if !list_cursor::enabled() {
                    let Root::Value(root) = &read.root else { unreachable!("no cursors when off") };
                    if path.is_empty() {
                        root.clone()
                    } else {
                        let d = self.fresh_temp();
                        out.push_str(&format!("let {} = {}; ", d, path_expr(root, path)));
                        d
                    }
                } else if of_list {
                    // A list is tested through its cursor, whose chunk says
                    // whether there is anything in it.
                    self.cursor_at(read, path, &mut out).0
                } else if path.is_empty() {
                    self.value_at(read, path, &mut out)
                } else {
                    let d = self.fresh_temp();
                    let value = self.value_at(read, path, &mut out);
                    out.push_str(&format!("let {} = {}; ", d, value));
                    d
                };
                // Bool dispatches on the raw value; everything else on a tag or a
                // primitive, which a `switch` turns into a jump table.
                let is_bool = matches!(
                    edges.first(),
                    Some((Test::Ctor { home, name, .. }, _))
                        if home.as_str() == "Basics" && matches!(name.as_str(), "True" | "False")
                );
                if is_bool {
                    // Exactly True/False — an if/else on the raw boolean.
                    let (true_sub, false_sub) = bool_edges(edges, default);
                    out.push_str(&format!("if ({}) {{ ", d));
                    if let Some(t) = true_sub {
                        out.push(self.emit_dtree(t, read, branches, tail, labels));
                    }
                    out.push_str(" } else { ");
                    if let Some(fsub) = false_sub {
                        out.push(self.emit_dtree(fsub, read, branches, tail, labels));
                    }
                    out.push_str(" }");
                    return out;
                }
                let disc = match edges.first() {
                    Some((Test::Chr(_), _)) => format!("{}.s", d),
                    Some((Test::Int(_), _)) | Some((Test::Str(_), _)) => d.clone(),
                    _ => format!("{}.$", d), // ctor tag, or list '::' / '[]'
                };
                // With no default the edges are every constructor there is
                // (`decision::Tree`): the last of them is what is left, and
                // is not asked for. And one question with two answers is an
                // `if`.
                let (asked, rest): (&[(Test, Tree)], Option<&Tree>) = match (default, edges.split_last()) {
                    (Some(d), _) => (edges, Some(&**d)),
                    (None, Some((last, before))) => (before, Some(&last.1)),
                    (None, None) => (edges, None),
                };
                let two = asked.len() == 1 && rest.is_some();
                if !two {
                    out.push_str(&format!("switch ({}) {{ ", disc));
                }
                for (test, sub) in asked {
                    match two {
                        true => out.push_str(&format!("if ({} === {}) {{ ", disc, test_label(test))),
                        false => out.push_str(&format!("case {}: {{ ", test_label(test))),
                    }
                    out.push(self.emit_dtree(sub, read, branches, tail, labels));
                    out.push_str(" } ");
                }
                out.push_str(if two { "else { " } else { "default: { " });
                match rest {
                    Some(d) => out.push(self.emit_dtree(d, read, branches, tail, labels)),
                    None => out.push_str(
                        "throw new Error('Missing case branch (compiler bug: exhaustiveness checking should have caught this)');",
                    ),
                }
                out.push_str(if two { " }" } else { " } }" });
                out
            }
        }
    }

    /// Where `expr` can be read from as often as wanted, if it is such a place
    /// (see the free function of the same name). A local held as a cursor is one
    /// only if its list is in a variable too.
    fn reusable_path(&self, expr: &can::Expr) -> Option<String> {
        match &expr.value {
            can::Expr_::VarLocal(name) => match self.cursors.get(name) {
                Some(CursorVar { held: Held::Eager(v), .. }) => Some(v.clone()),
                Some(_) => None,
                None => Some(self.local(name)),
            },
            can::Expr_::Access(record, field) => {
                Some(format!("{}.{}", self.reusable_path(record)?, field.value))
            }
            _ => None,
        }
    }

    /// A call the function being emitted makes to itself, written as a call of
    /// the entry that takes its cursors, when it has one and every cursor
    /// argument is a local. Any local will do: one that is not held as a cursor
    /// is a list, and a list is a cursor at its own index.
    fn worker_call(&mut self, func: &can::Expr, args: &[can::Expr]) -> Option<Mapped> {
        let cursor_fn = self.cursor_fn.as_ref()?;
        let worker = cursor_fn.worker.clone()?;
        let own = &cursor_fn.own;
        if !is_self_ref(func, &own.name, own.kind) || args.len() != own.arity {
            return None;
        }
        let positions = own.positions.clone();
        if positions.iter().any(|&i| !matches!(args[i].value, can::Expr_::VarLocal(_))) {
            return None;
        }
        let mut out = Mapped::raw(format!("{}(", worker));
        // (A cursor argument is a local, and is read below as its cursor.)
        let values = self.operands(&args.iter().collect::<Vec<_>>());
        for (i, (arg, value)) in args.iter().zip(values).enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            match &arg.value {
                can::Expr_::VarLocal(local) if positions.contains(&i) => {
                    match self.cursors.get(local) {
                        Some(cursor) => out.push_str(&format!("{}, {}", cursor.n, cursor.o)),
                        None => {
                            let local = self.local(local);
                            out.push_str(&format!("{local}, {local}.o"));
                        }
                    }
                }
                _ => out.push(value),
            }
        }
        out.push_str(")");
        Some(out)
    }

    fn let_decl_stmts(&mut self, decl: &can::LetDecl, out: &mut Mapped) {
        match decl {
            can::LetDecl::Def(def) => self.let_def(def, out),
            can::LetDecl::Recursive(defs) => {
                for def in defs {
                    self.let_def(def, out);
                }
            }
            can::LetDecl::Destruct(pattern, value) => {
                // As with `case`: destructuring something already reachable by
                // name reads it where it stands, rather than aliasing it first.
                let temp = match self.reusable_path(value) {
                    Some(path) => path,
                    None => {
                        let temp = self.fresh_temp();
                        self.bind(&temp, value, out);
                        temp
                    }
                };
                let mut bindings = Vec::new();
                destructure(pattern, &temp, &mut bindings);
                for (name, path) in bindings {
                    out.push_str(&format!("let {} = {}; ", sanitize(&name), path));
                }
            }
        }
    }

    fn let_def(&mut self, def: &can::Def, out: &mut Mapped) {
        let name = sanitize(&def.name.value);
        if def.args.is_empty() && !matches!(def.body.value, can::Expr_::Lambda(..)) {
            // The statements of the value assign to the name. If the value
            // has the same name for something of its own (alm lets it, where
            // elm calls it shadowing), they would assign to that: they get a
            // variable no program can name.
            if self.wants_block(&def.body) && rebinds(&def.body, &def.name.value) {
                let temp = self.fresh_temp();
                self.bind(&temp, &def.body, out);
                out.push_str(&format!("let {} = {}; ", name, temp));
            } else {
                self.bind(&name, &def.body, out);
            }
            return;
        }
        let worker_name = format!("{}$c", name);
        let (worker, value) = self.def_parts(def, SelfRef::Local, &worker_name);
        if let Some(worker) = worker {
            out.push_str(&format!("let {} = ", worker_name));
            out.push(worker);
            out.push_str("; ");
        }
        out.push_str(&format!("let {} = ", name));
        out.push(value);
        out.push_str("; ");
    }

    // EXPRESSIONS

    fn expr(&mut self, expr: &can::Expr) -> Mapped {
        use can::Expr_::*;
        let mut m = match &expr.value {
            Chr(c) => Mapped::raw(format!("_Utils_chr({})", js_string(&c.to_string()))),
            Str(s) => Mapped::raw(js_string(s)),
            Int(n) => Mapped::raw(n.to_string()),
            Float(f) => {
                let s = f.to_string();
                Mapped::raw(
                    if s.contains('.') || s.contains('e') || s.contains("Infinity") {
                        s
                    } else {
                        format!("{}.0", s)
                    },
                )
            }
            VarLocal(name) => Mapped::raw(match self.cursors.get(name) {
                Some(cursor) => cursor.value(),
                None => self.local(name),
            }),
            VarTopLevel(name) => {
                // Inside a value cycle, a reference to another value member is
                // a call to its lazy thunk so it is forced on demand.
                if self.cyclic_values.contains(name) {
                    Mapped::raw(format!("{}()", self.cyclic_global(name)))
                } else {
                    Mapped::raw(self.global(name))
                }
            }
            VarForeign(module, name) => Mapped::raw(foreign(module, name)),
            VarCtor(home, _union, ctor) => Mapped::raw(self.ctor_ref(home, ctor)),
            List(items) => {
                if items.is_empty() {
                    Mapped::raw("_List_Nil")
                } else {
                    let mut out = Mapped::raw("_List_fromArray([");
                    let items = self.operands(&items.iter().collect::<Vec<_>>());
                    for (i, item) in items.into_iter().enumerate() {
                        if i > 0 {
                            out.push_str(", ");
                        }
                        out.push(item);
                    }
                    out.push_str("])");
                    out
                }
            }
            Negate(inner) => {
                let mut out = Mapped::raw("-(");
                out.push(self.expr(inner));
                out.push_str(")");
                out
            }
            Binop(op, home, function, left, right) => {
                self.binop(op, home, function, left, right, expr.region)
            }
            Lambda(args, body) => match record_ctor_fields(args, body) {
                // A record type-alias constructor used as a value: emit a shared,
                // memoized constructor so `(==)` matches elm (see _Record_ctor).
                Some(fields) => Mapped::raw(format!("_Record_ctor('{}')", fields)),
                None => self.function(args, body),
            },
            Call(func, args) => {
                if let Some(call) = self.worker_call(func, args) {
                    let mut call = call;
                    call.mark(expr.region);
                    return call;
                }
                // `modBy 10 n`, the modulus a number above zero written there:
                // the arithmetic, with nothing to ask about the modulus and no
                // call. `%` takes its sign from `n`, so the modulus is added
                // to a remainder below zero, the remainder in a variable in
                // front: `r < 0 ? r + 10 : r + 0`. (Without a test,
                // `r + ((r >> 31) & 10)`, it was slower in three programs of
                // four: the engine has a remainder it took of a product as a
                // Float, and a test that goes one way costs a loop nothing.)
                //
                // Where no statement can go in front, the modulus is added to
                // every remainder and the remainder taken again: a second
                // division, and in a loop that carries the result round, one
                // the next turn waits for.
                //
                // (Where `%` gives a zero that is negative, `modBy 2 -4`, both
                // give the zero an Int has; the call gave the negative one.)
                if let (VarForeign(home, name), [modulus, n]) = (&func.value, args.as_slice()) {
                    if home.as_str() == "Basics" && name.as_str() == "modBy" {
                        if let Int(m) = modulus.value {
                            if m > 0 && m < (1 << 31) && self.hoist {
                                let temp = self.fresh_temp();
                                let value = self.expr(n);
                                let mut statement = Mapped::raw(format!("let {} = (", temp));
                                statement.push(value);
                                statement.push_str(&format!(" % {m}); "));
                                self.pre.push(statement);
                                let mut out = Mapped::raw(format!("({temp} < 0 ? {temp} + {m} : {temp} + 0)"));
                                out.mark(expr.region);
                                return out;
                            }
                            if m > 0 && m < (1 << 31) {
                                let mut out = Mapped::raw("(((");
                                out.push(self.expr(n));
                                out.push_str(&format!(" % {m}) + {m}) % {m})"));
                                out.mark(expr.region);
                                return out;
                            }
                        }
                    }
                }
                let mut all: Vec<&can::Expr> = vec![&**func];
                all.extend(args.iter());
                let mut arg_js = self.operands(&all);
                let func_js = arg_js.remove(0);
                let mut out = Mapped::default();
                if arg_js.len() == 1 {
                    let mut arg_iter = arg_js.into_iter();
                    out.push(callable(func_js));
                    out.push_str("(");
                    out.push(arg_iter.next().unwrap());
                    out.push_str(")");
                } else {
                    out.push_str(&format!("A{}(", arg_js.len()));
                    out.push(func_js);
                    for a in arg_js {
                        out.push_str(", ");
                        out.push(a);
                    }
                    out.push_str(")");
                }
                out
            }
            // A `case` that is little more than a question about a value
            // with a name. If the value has none, it is given one in front.
            Case(scrutinee, branches)
                if hoist_enabled()
                    && compact_branches(branches)
                    && (self.hoist || self.reusable_path(scrutinee).is_some()) =>
            {
                let root = match self.reusable_path(scrutinee) {
                    Some(path) => path,
                    None => {
                        let temp = self.fresh_temp();
                        let value = self.expr(scrutinee);
                        let mut statement = Mapped::raw(format!("let {} = ", temp));
                        statement.push(value);
                        statement.push_str("; ");
                        self.pre.push(statement);
                        temp
                    }
                };
                self.case_expr(&root, branches)
            }
            // A `let`, a `case`, or an `if` with one of them in it, where
            // statements can go in front: they leave the value in a variable.
            Let(..) | Case(..) | If(..) if self.hoist && self.wants_block(expr) => {
                let temp = self.fresh_temp();
                let mut statement = Mapped::raw(format!("let {}; ", temp));
                statement.push(self.assigned(expr, &temp));
                statement.push_str(" ");
                self.pre.push(statement);
                Mapped::raw(temp)
            }
            If(branches, otherwise) => {
                // Only one branch is worked out, so nothing in a branch may
                // put a statement in front of the whole.
                let was = std::mem::replace(&mut self.hoist, false);
                let mut out = Mapped::default();
                for (condition, branch) in branches {
                    out.push_str("(");
                    out.push(self.expr(condition));
                    out.push_str(" ? ");
                    out.push(self.expr(branch));
                    out.push_str(" : ");
                }
                out.push(self.expr(otherwise));
                out.push_str(&")".repeat(branches.len()));
                self.hoist = was;
                out
            }
            // A function made and called where it stands, with the statements
            // in it.
            Let(..) | Case(..) => {
                let outer = std::mem::take(&mut self.pre);
                let was = std::mem::replace(&mut self.hoist, false);
                self.depth += 1;
                let mut out = Mapped::raw("(function () { ");
                out.push(self.stmts(expr, &Tail::Return));
                out.push_str(" })()");
                self.depth -= 1;
                self.hoist = was;
                self.pre = outer;
                out
            }
            Accessor(field) => Mapped::raw(format!("function ($) {{ return $.{}; }}", field)),
            Access(record, field) => {
                let mut out = self.expr(record);
                out.push_str(&format!(".{}", field.value));
                out
            }
            // A spread, not a call to a loop over the record's keys: the
            // engine copies an object whose shape it has seen in one step,
            // and the copy has that shape, with its fields in the order the
            // record was made with (which is the order `Debug.toString`
            // prints them in).
            Update(record, fields) => {
                let mut all: Vec<&can::Expr> = vec![&**record];
                all.extend(fields.iter().map(|(_, value)| value));
                let mut values = self.operands(&all).into_iter();
                let mut out = Mapped::raw("{ ...");
                out.push(values.next().unwrap());
                for ((field, _), value) in fields.iter().zip(values) {
                    out.push_str(&format!(", {}: ", field.value));
                    out.push(value);
                }
                out.push_str(" }");
                out
            }
            Record(fields) => {
                let values = self.operands(&fields.iter().map(|(_, value)| value).collect::<Vec<_>>());
                let mut out = Mapped::raw("{ ");
                for (i, ((field, _), value)) in fields.iter().zip(values).enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    out.push_str(&format!("{}: ", field.value));
                    out.push(value);
                }
                out.push_str(" }");
                out
            }
            Unit => Mapped::raw("_Utils_Tuple0"),
            Shader(shader) => {
                // Same object shape Elm's kernel expects: the GLSL source plus
                // a name->name map for each attribute and uniform.
                let obj = |names: &[Name]| -> String {
                    let entries: Vec<String> = names
                        .iter()
                        .map(|n| format!("{}: {}", n, js_string(n.as_str())))
                        .collect();
                    format!("{{{}}}", entries.join(", "))
                };
                Mapped::raw(format!(
                    "{{ src: {}, attributes: {}, uniforms: {} }}",
                    js_string(&shader.src),
                    obj(&shader.attributes),
                    obj(&shader.uniforms)
                ))
            }
            Tuple(a, b, rest) => {
                let mut out = match rest.first() {
                    None => Mapped::raw("{ $: '#2', a: "),
                    Some(_) => Mapped::raw("{ $: '#3', a: "),
                };
                let mut all: Vec<&can::Expr> = vec![&**a, &**b];
                all.extend(rest.first());
                let mut items = self.operands(&all).into_iter();
                out.push(items.next().unwrap());
                out.push_str(", b: ");
                out.push(items.next().unwrap());
                if let Some(c) = items.next() {
                    out.push_str(", c: ");
                    out.push(c);
                }
                out.push_str(" }");
                out
            }
        };
        // Every expression records a mapping at its generated start.
        //
        // No `names` entry goes here, though the machinery for one exists. A
        // debugger resolves an identifier's original name through the map entry
        // *covering* its position — the nearest at or before it — so an entry
        // that names one token also renames every later identifier that has no
        // entry of its own. Naming references but not declarations showed a
        // function's parameters under the function's name, and a `let` binding
        // under whatever value happened to precede it. Names may only go in once
        // every declaration carries one; see `emit_binding_names` in the design
        // notes for what that needs.
        m.mark(expr.region);
        m
    }

    fn ctor_ref(&mut self, home: &Name, ctor: &can::Ctor) -> String {
        match (home.as_str(), ctor.name.as_str()) {
            ("Basics", "True") => "true".to_string(),
            ("Basics", "False") => "false".to_string(),
            _ if home == self.module_name() => self.global(&ctor.name),
            _ => foreign(home, &ctor.name),
        }
    }

    /// Inline the hot-path operators exactly like Generate/JavaScript does;
    /// fall back to the kernel functions otherwise.
    fn binop(
        &mut self,
        op: &Name,
        home: &Name,
        function: &Name,
        left: &can::Expr,
        right: &can::Expr,
        region: Region,
    ) -> Mapped {
        // `a && b` works `b` out only if `a` is true. If `b` needs statements
        // run first, the whole of it is statements: `a` to a variable, and
        // `b` to the same one inside an `if`.
        let short = matches!(op.as_str(), "&&" | "||");
        if short && self.hoist && wants_stmts(right) {
            let temp = self.fresh_temp();
            let l = self.expr(left);
            let mut statement = Mapped::raw(format!("let {} = ", temp));
            statement.push(l);
            statement.push_str(&format!("; if ({}{}) ", if op.as_str() == "||" { "!" } else { "" }, temp));
            if matches!(right.value, can::Expr_::Let(..)) && self.wants_block(right) {
                // (A block already.)
                statement.push(self.assigned(right, &temp));
                statement.push_str(" ");
            } else if self.wants_block(right) {
                statement.push_str("{ ");
                statement.push(self.assigned(right, &temp));
                statement.push_str(" } ");
            } else {
                let (pre, r) = self.lifted(right);
                statement.push_str("{ ");
                statement.push(pre);
                statement.push_str(&format!("{} = ", temp));
                statement.push(r);
                statement.push_str("; } ");
            }
            self.pre.push(statement);
            return Mapped::raw(temp);
        }
        // `modBy 2 n == 0`: a remainder is zero when the modulus of it is,
        // whatever its sign, so this is `n % 2 === 0` and nothing more.
        if matches!(op.as_str(), "==" | "/=") {
            if let Some((m, n)) = divides(left, right).or_else(|| divides(right, left)) {
                let mut out = Mapped::raw("((");
                out.push(self.expr(n));
                out.push_str(&format!(" % {m}) {} 0)", if op.as_str() == "==" { "===" } else { "!==" }));
                return out;
            }
        }
        // `a |> f` is `f(a)`, and JavaScript works `f` out first.
        let (l, r) = if op.as_str() == "|>" {
            let mut both = self.operands(&[right, left]).into_iter();
            let r = both.next().unwrap();
            (both.next().unwrap(), r)
        } else if short {
            // The right is only worked out if the left says so: nothing in
            // it may put a statement in front. (`wants_stmts` said nothing
            // has to.)
            let l = self.expr(left);
            let was = std::mem::replace(&mut self.hoist, false);
            let r = self.expr(right);
            self.hoist = was;
            (l, r)
        } else {
            let mut both = self.operands(&[left, right]).into_iter();
            (both.next().unwrap(), both.next().unwrap())
        };
        // `pre l mid r suf` — the shape almost every operator takes.
        let bin = |pre: &str, mid: &str, suf: &str, l: Mapped, r: Mapped| {
            let mut m = Mapped::raw(pre);
            m.push(l);
            m.push_str(mid);
            m.push(r);
            m.push_str(suf);
            m
        };
        // Inline `<`, `<=`, `>`, `>=` to native JS operators when the operands
        // are scalar comparables (Int/Float/Char/String) — the hot case. For
        // lists/tuples (or unknown types) fall back to `_Utils_cmp`, which is
        // the only correct choice there. Matches Elm's --optimize codegen.
        // The type checker is who knows: native `<` on Int/Float/Char/String
        // matches `_Utils_cmp`, and it recorded which comparisons are those.
        let scalar = self.scalar_comparisons.contains(&region);
        match op.as_str() {
            "+" => bin("(", " + ", ")", l, r),
            "-" => bin("(", " - ", ")", l, r),
            "*" => bin("(", " * ", ")", l, r),
            "/" => bin("(", " / ", ")", l, r),
            "//" => bin("((", " / ", ") | 0)", l, r),
            "^" => bin("Math.pow(", ", ", ")", l, r),
            // `_Utils_eq` on two numbers, strings or booleans answers
            // `x === y` and nothing more, after a call and a look at what it
            // was given.
            "==" if scalar => bin("(", " === ", ")", l, r),
            "/=" if scalar => bin("(", " !== ", ")", l, r),
            "==" => bin("_Utils_eq(", ", ", ")", l, r),
            "/=" => bin("(!_Utils_eq(", ", ", "))", l, r),
            "<" if scalar => bin("(", " < ", ")", l, r),
            ">" if scalar => bin("(", " > ", ")", l, r),
            "<=" if scalar => bin("(", " <= ", ")", l, r),
            ">=" if scalar => bin("(", " >= ", ")", l, r),
            "<" => bin("(_Utils_cmp(", ", ", ") < 0)", l, r),
            ">" => bin("(_Utils_cmp(", ", ", ") > 0)", l, r),
            "<=" => bin("(_Utils_cmp(", ", ", ") < 1)", l, r),
            ">=" => bin("(_Utils_cmp(", ", ", ") > -1)", l, r),
            "&&" => bin("(", " && ", ")", l, r),
            "||" => bin("(", " || ", ")", l, r),
            "++" => bin("_Utils_ap(", ", ", ")", l, r),
            "::" => bin("_List_Cons(", ", ", ")", l, r),
            "|>" => {
                let mut m = callable(r);
                m.push_str("(");
                m.push(l);
                m.push_str(")");
                m
            }
            "<|" => {
                let mut m = callable(l);
                m.push_str("(");
                m.push(r);
                m.push_str(")");
                m
            }
            _ => {
                let mut m = Mapped::raw(format!("A2({}, ", foreign(home, function)));
                m.push(l);
                m.push_str(", ");
                m.push(r);
                m.push_str(")");
                m
            }
        }
    }
}

enum Tail {
    Return,
    Loop {
        name: Name,
        self_kind: SelfRef,
        params: Vec<LoopParam>,
        /// The JS array the loop is building the front of its result in, when
        /// `x :: f rest` goes round the loop.
        onto: Option<String>,
    },
    /// The value goes to the variable `target`. Inside a `case`, `exit` is
    /// the label of the block to leave once it has.
    Assign { target: String, exit: Option<String> },
}

/// Whether a `case` or a `let` in the middle of an expression is written as
/// statements in front of the statement it is in. `ALM_NO_JS_HOIST=1` makes
/// each a function called where it is written, as elm does.
fn hoist_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("ALM_NO_JS_HOIST").is_err())
}

/// Whether a `case` with these branches comes out as `if`s with a branch in
/// each arm: every question it asks has two answers, and no branch is reached
/// from two places (which would make it a block that the others jump to).
fn only_ifs(branches: &[(can::Pattern, can::Expr)]) -> bool {
    use crate::decision::{Test, Tree};
    fn two_way(tree: &Tree) -> bool {
        match tree {
            Tree::Leaf { .. } | Tree::Fail => true,
            Tree::Switch { edges, default, .. } => {
                let is_bool = matches!(
                    edges.first(),
                    Some((Test::Ctor { home, name, .. }, _))
                        if home.as_str() == "Basics" && matches!(name.as_str(), "True" | "False")
                );
                (is_bool || edges.len() + default.is_some() as usize == 2)
                    && edges.iter().all(|(_, sub)| two_way(sub))
                    && default.as_deref().is_none_or(two_way)
            }
        }
    }
    if !case_opt_enabled() {
        return false;
    }
    let patterns: Vec<can::Pattern> = branches.iter().map(|(p, _)| p.clone()).collect();
    match crate::decision::compile(&patterns) {
        Some(tree) => {
            two_way(&tree)
                && crate::decision::leaf_counts(&tree, branches.len()).iter().all(|&n| n <= 1)
        }
        // No question at all: the first branch, and nothing after it.
        None => branches.first().is_some_and(|(pattern, _)| is_irrefutable(pattern)),
    }
}

/// Whether a `case` with these branches can be a JavaScript expression
/// (`Generator::case_expr`): a few questions, each answered by an expression,
/// with the variables of the patterns read where they are in the value.
///
/// So no branch may give one of those names to something else (alm lets it),
/// and no function made in a branch may read one: it would read the value's
/// variable when it is called, and a loop may by then have given that
/// variable something else to hold.
fn compact_branches(branches: &[(can::Pattern, can::Expr)]) -> bool {
    fn flat(pattern: &can::Pattern) -> bool {
        use can::Pattern_::*;
        match &pattern.value {
            Anything | Var(_) | Record(_) | Unit | Chr(_) | Str(_) | Int(_) => true,
            Alias(inner, _) => flat(inner),
            Tuple(a, b, rest) => flat(a) && flat(b) && rest.iter().all(flat),
            Ctor(_, _, _, args) => args.iter().all(flat),
            // A list is read through a cursor, with statements.
            List(_) | Cons(..) => false,
        }
    }
    let Some((_, asked)) = branches.split_last() else { return false };
    branches.len() <= 4
        && asked.iter().all(|(pattern, _)| !is_irrefutable(pattern))
        && branches.iter().all(|(pattern, body)| {
            let mut bindings = Vec::new();
            flat(pattern) && !wants_stmts(body) && {
                destructure(pattern, "", &mut bindings);
                let names: Vec<&str> = bindings.iter().map(|(name, _)| name.as_str()).collect();
                names.is_empty() || !disturbs(body, &names, false)
            }
        })
}

/// `modBy m n` with `m` a number above zero written there, compared with a
/// zero written there: `m` as it is written in JavaScript, and `n`.
fn divides<'a>(call: &'a can::Expr, zero: &can::Expr) -> Option<(String, &'a can::Expr)> {
    let (can::Expr_::Call(func, args), can::Expr_::Int(0)) = (&call.value, &zero.value) else { return None };
    match (&func.value, args.as_slice()) {
        (can::Expr_::VarForeign(home, name), [modulus, n])
            if home.as_str() == "Basics" && name.as_str() == "modBy" =>
        {
            match modulus.value {
                can::Expr_::Int(m) if m > 0 => Some((m.to_string(), n)),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Whether `expr` gives one of `names` to something else, or reads one in a
/// function it makes (`made` says `expr` is in one).
fn disturbs(expr: &can::Expr, names: &[&str], made: bool) -> bool {
    use can::Expr_::*;
    let binds = |pattern: &can::Pattern| {
        let mut bindings = Vec::new();
        destructure(pattern, "", &mut bindings);
        bindings.iter().any(|(name, _)| names.contains(&name.as_str()))
    };
    let go = |e: &can::Expr| disturbs(e, names, made);
    let in_def = |def: &can::Def| {
        names.contains(&def.name.value.as_str())
            || def.args.iter().any(binds)
            || disturbs(&def.body, names, made || !def.args.is_empty())
    };
    match &expr.value {
        VarLocal(name) => made && names.contains(&name.as_str()),
        VarTopLevel(_) | VarForeign(..) | VarCtor(..) | Chr(_) | Str(_) | Int(_) | Float(_)
        | Accessor(_) | Unit | Shader(_) => false,
        Lambda(params, body) => params.iter().any(binds) || disturbs(body, names, true),
        List(items) => items.iter().any(go),
        Negate(inner) | Access(inner, _) => go(inner),
        Binop(_, _, _, left, right) => go(left) || go(right),
        Call(func, args) => go(func) || args.iter().any(go),
        If(branches, otherwise) => branches.iter().any(|(c, b)| go(c) || go(b)) || go(otherwise),
        Let(decls, body) => {
            decls.iter().any(|decl| match decl {
                can::LetDecl::Def(def) => in_def(def),
                can::LetDecl::Recursive(defs) => defs.iter().any(in_def),
                can::LetDecl::Destruct(pattern, value) => binds(pattern) || go(value),
            }) || go(body)
        }
        Case(scrutinee, branches) => {
            go(scrutinee) || branches.iter().any(|(pattern, branch)| binds(pattern) || go(branch))
        }
        Update(record, fields) => go(record) || fields.iter().any(|(_, v)| go(v)),
        Record(fields) => fields.iter().any(|(_, v)| go(v)),
        Tuple(a, b, rest) => go(a) || go(b) || rest.iter().any(go),
    }
}

/// A variable the compiler made (`fresh_temp`). No name of a program's starts
/// with an underscore.
fn is_temp(js: &str) -> bool {
    js.strip_prefix("_v").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether `expr` gives `name` to something, outside the functions it makes: a
/// `let`, or a variable of a pattern.
fn rebinds(expr: &can::Expr, name: &Name) -> bool {
    use can::Expr_::*;
    fn pattern(p: &can::Pattern, name: &Name) -> bool {
        let mut bindings = Vec::new();
        destructure(p, "", &mut bindings);
        bindings.iter().any(|(bound, _)| bound == name.as_str())
    }
    match &expr.value {
        VarLocal(_) | VarTopLevel(_) | VarForeign(..) | VarCtor(..) | Chr(_) | Str(_) | Int(_)
        | Float(_) | Lambda(..) | Accessor(_) | Unit | Shader(_) => false,
        List(items) => items.iter().any(|e| rebinds(e, name)),
        Negate(inner) | Access(inner, _) => rebinds(inner, name),
        Binop(_, _, _, left, right) => rebinds(left, name) || rebinds(right, name),
        Call(func, args) => rebinds(func, name) || args.iter().any(|e| rebinds(e, name)),
        If(branches, otherwise) => {
            branches.iter().any(|(c, b)| rebinds(c, name) || rebinds(b, name)) || rebinds(otherwise, name)
        }
        Let(decls, body) => {
            decls.iter().any(|decl| match decl {
                can::LetDecl::Def(def) => def.name.value == *name || rebinds(&def.body, name),
                can::LetDecl::Recursive(defs) => {
                    defs.iter().any(|def| def.name.value == *name || rebinds(&def.body, name))
                }
                can::LetDecl::Destruct(p, value) => pattern(p, name) || rebinds(value, name),
            }) || rebinds(body, name)
        }
        Case(scrutinee, branches) => {
            rebinds(scrutinee, name)
                || branches.iter().any(|(p, branch)| pattern(p, name) || rebinds(branch, name))
        }
        Update(record, fields) => rebinds(record, name) || fields.iter().any(|(_, v)| rebinds(v, name)),
        Record(fields) => fields.iter().any(|(_, v)| rebinds(v, name)),
        Tuple(a, b, rest) => rebinds(a, name) || rebinds(b, name) || rest.iter().any(|e| rebinds(e, name)),
    }
}

/// Whether working `expr` out takes a statement: there is a `case` or a `let`
/// in it somewhere, outside the functions it makes.
fn wants_stmts(expr: &can::Expr) -> bool {
    use can::Expr_::*;
    match &expr.value {
        Let(..) => true,
        // (Not one that is an expression: see `Generator::case_expr`.)
        Case(scrutinee, branches) => {
            fn named(expr: &can::Expr) -> bool {
                match &expr.value {
                    can::Expr_::VarLocal(_) => true,
                    can::Expr_::Access(record, _) => named(record),
                    _ => false,
                }
            }
            !(named(scrutinee) && compact_branches(branches))
        }
        VarLocal(_) | VarTopLevel(_) | VarForeign(..) | VarCtor(..) | Chr(_) | Str(_) | Int(_)
        | Float(_) | Lambda(..) | Accessor(_) | Unit | Shader(_) => false,
        List(items) => items.iter().any(wants_stmts),
        Negate(inner) | Access(inner, _) => wants_stmts(inner),
        Binop(_, _, _, left, right) => wants_stmts(left) || wants_stmts(right),
        Call(func, args) => wants_stmts(func) || args.iter().any(wants_stmts),
        If(branches, otherwise) => {
            branches.iter().any(|(c, b)| wants_stmts(c) || wants_stmts(b)) || wants_stmts(otherwise)
        }
        Update(record, fields) => wants_stmts(record) || fields.iter().any(|(_, v)| wants_stmts(v)),
        Record(fields) => fields.iter().any(|(_, v)| wants_stmts(v)),
        Tuple(a, b, rest) => wants_stmts(a) || wants_stmts(b) || rest.iter().any(wants_stmts),
    }
}

/// Does the body contain a call to itself in tail position?
fn has_self_tail_call(name: &Name, self_kind: SelfRef, arity: usize, body: &can::Expr) -> bool {
    use can::Expr_::*;
    match &body.value {
        Call(func, args) => is_self_ref(func, name, self_kind) && args.len() == arity,
        If(branches, otherwise) => {
            branches
                .iter()
                .any(|(_, b)| has_self_tail_call(name, self_kind, arity, b))
                || has_self_tail_call(name, self_kind, arity, otherwise)
        }
        Let(decls, inner) => {
            // A shadowing let definition would capture the name.
            let shadowed = decls.iter().any(|decl| match decl {
                can::LetDecl::Def(def) => def.name.value == *name,
                can::LetDecl::Recursive(defs) => defs.iter().any(|d| d.name.value == *name),
                can::LetDecl::Destruct(..) => false,
            });
            !shadowed && has_self_tail_call(name, self_kind, arity, inner)
        }
        Case(_, branches) => branches
            .iter()
            .any(|(_, b)| has_self_tail_call(name, self_kind, arity, b)),
        Binop(op, _, _, _, right) if matches!(op.as_str(), "||" | "&&") => {
            has_self_tail_call(name, self_kind, arity, right)
        }
        _ => false,
    }
}

/// Does the body contain, in tail position, a cons onto a call to itself?
fn has_cons_tail_call(name: &Name, self_kind: SelfRef, arity: usize, body: &can::Expr) -> bool {
    use can::Expr_::*;
    match &body.value {
        Binop(..) => list_cursor::cons_onto_self(body, name, self_kind, arity).is_some(),
        If(branches, otherwise) => {
            branches
                .iter()
                .any(|(_, b)| has_cons_tail_call(name, self_kind, arity, b))
                || has_cons_tail_call(name, self_kind, arity, otherwise)
        }
        Let(_, inner) => has_cons_tail_call(name, self_kind, arity, inner),
        Case(_, branches) => branches
            .iter()
            .any(|(_, b)| has_cons_tail_call(name, self_kind, arity, b)),
        _ => false,
    }
}

/// Wrap a generated function expression in parens when required so it can
/// be called directly.
fn callable(js: Mapped) -> Mapped {
    if js.text.starts_with("function") {
        let mut m = Mapped::raw("(");
        m.push(js);
        m.push_str(")");
        m
    } else {
        js
    }
}

fn foreign(module: &Name, name: &Name) -> String {
    format!("${}${}", module.as_str().replace('.', "$"), sanitize(name))
}

/// Recognize a record type-alias constructor lambda as produced by
/// `record_alias_ctor` in canonicalization: args are `_r0.._r{n-1}` in order and
/// the body is a record whose i-th field's value is exactly `_r{i}`. Returns the
/// comma-joined field names, so codegen can emit a shared memoized constructor
/// (so equality of records built from the constructor matches elm's semantics).
fn record_ctor_fields(args: &[can::Pattern], body: &can::Expr) -> Option<String> {
    let n = args.len();
    if n == 0 {
        return None;
    }
    for (i, arg) in args.iter().enumerate() {
        match &arg.value {
            can::Pattern_::Var(name) if name.as_str() == format!("_r{}", i) => {}
            _ => return None,
        }
    }
    let fields = match &body.value {
        can::Expr_::Record(fields) => fields,
        _ => return None,
    };
    if fields.len() != n {
        return None;
    }
    let mut names = Vec::with_capacity(n);
    for (i, (fname, fexpr)) in fields.iter().enumerate() {
        match &fexpr.value {
            can::Expr_::VarLocal(vn) if vn.as_str() == format!("_r{}", i) => {}
            _ => return None,
        }
        names.push(fname.value.as_str().to_string());
    }
    Some(names.join(","))
}

/// Emit one union constructor: a value for arity 0, otherwise a curried
/// function building the tagged object.
fn emit_ctor(out: &mut String, module_var: &str, ctor_name: &str, arity: usize) {
    let var = format!("{}${}", module_var, sanitize(ctor_name));
    if arity == 0 {
        writeln!(out, "var {} = {{ $: '{}' }};", var, ctor_name).unwrap();
        return;
    }
    let params: Vec<String> = (0..arity).map(field_name).collect();
    let fields: Vec<String> = params.iter().map(|p| format!("{}: {}", p, p)).collect();
    let body = format!(
        "function ({}) {{ return {{ $: '{}', {} }}; }}",
        params.join(", "),
        ctor_name,
        fields.join(", ")
    );
    if arity == 1 {
        writeln!(out, "var {} = {};", var, body).unwrap();
    } else {
        writeln!(out, "var {} = F{}({});", var, arity, body).unwrap();
    }
}

/// The variable bindings of the first leaf for `branch` in `tree`. Every leaf
/// for a given branch binds the same names to the same paths, so a shared join
/// point can use these.
fn first_leaf_binds(
    tree: &crate::decision::Tree,
    branch: usize,
) -> Option<Vec<(crate::data::Name, crate::decision::Path)>> {
    use crate::decision::Tree;
    match tree {
        Tree::Leaf { branch: b, binds } if *b == branch => Some(binds.clone()),
        Tree::Leaf { .. } | Tree::Fail => None,
        Tree::Switch { edges, default, .. } => edges
            .iter()
            .find_map(|(_, sub)| first_leaf_binds(sub, branch))
            .or_else(|| default.as_deref().and_then(|d| first_leaf_binds(d, branch))),
    }
}

/// The JS expression reaching `path` from the scrutinee bound in `root`.
fn path_expr(root: &str, path: &[crate::decision::Step]) -> String {
    use crate::decision::Step;
    let mut s = root.to_string();
    for step in path {
        s = match step {
            // Constructor args and tuple elements are both `.a`/`.b`/... slots.
            Step::Arg(i) | Step::Elem(i) => format!("{}.{}", s, field_name(*i as usize)),
            Step::Field(f) => format!("{}.{}", s, f),
            Step::Head => format!("_List_head({})", s),
            Step::Tail => format!("_List_tail({})", s),
        };
    }
    s
}

/// The `case` label for a decision-tree test (constructor tag / list marker /
/// literal). Not used for bools, which dispatch on the raw value.
fn test_label(test: &crate::decision::Test) -> String {
    use crate::decision::Test;
    match test {
        Test::Ctor { name, .. } => format!("'{}'", name),
        Test::Cons => "'::'".to_string(),
        Test::Nil => "'[]'".to_string(),
        Test::Int(n) => n.to_string(),
        Test::Str(s) => js_string(s),
        Test::Chr(c) => js_string(&c.to_string()),
    }
}

/// Split a bool `Switch`'s edges into its `True` and `False` subtrees, filling a
/// missing side from the `default`.
fn bool_edges<'a>(
    edges: &'a [(crate::decision::Test, crate::decision::Tree)],
    default: &'a Option<Box<crate::decision::Tree>>,
) -> (Option<&'a crate::decision::Tree>, Option<&'a crate::decision::Tree>) {
    use crate::decision::Test;
    let find = |want: &str| {
        edges
            .iter()
            .find(|(t, _)| matches!(t, Test::Ctor { name, .. } if name.as_str() == want))
            .map(|(_, sub)| sub)
    };
    let dflt = default.as_deref();
    (find("True").or(dflt), find("False").or(dflt))
}

fn field_name(index: usize) -> String {
    // a, b, ..., z, a1, b1, ...
    let letter = (b'a' + (index % 26) as u8) as char;
    if index < 26 {
        letter.to_string()
    } else {
        format!("{}{}", letter, index / 26)
    }
}

/// Compute variable bindings for an irrefutable pattern (function args and
/// destructuring lets).
fn destructure(pattern: &can::Pattern, path: &str, bindings: &mut Vec<(String, String)>) {
    let mut tests = Vec::new();
    pattern_tests(pattern, path, &mut tests, bindings);
    // Irrefutable patterns generate no tests (the type checker has made
    // sure of it, except for single-ctor unions which always match).
}

/// Compute the tests and bindings for matching `pattern` against `path`.
/// A single-value discriminant a `case` branch can be dispatched on with a
/// `switch` — the constructor tag, or an int/string/char literal — when the rest
/// of the branch's pattern is irrefutable (so the tag/literal is the only test).
enum Disc {
    Ctor(String),
    Int(i64),
    Str(String),
    Chr(char),
}

/// If `pattern`'s only refutable test is a top-level discriminant (constructor
/// tag or literal) with everything below it irrefutable, return that
/// discriminant. Such branches can share a `switch` whose label is the
/// discriminant and whose body needs no residual test.
fn top_discriminant(pattern: &can::Pattern) -> Option<Disc> {
    use can::Pattern_::*;
    match &pattern.value {
        Int(n) => Some(Disc::Int(*n)),
        Str(s) => Some(Disc::Str(s.clone())),
        Chr(c) => Some(Disc::Chr(*c)),
        Ctor(home, _union, ctor, args) => {
            // Bools compile to `=== true/false`, not a tag; single-ctor unions
            // have no tag test at all. Neither benefits from a switch.
            if (home.as_str() == "Basics" && matches!(ctor.name.as_str(), "True" | "False"))
                || ctor.num_ctors <= 1
            {
                return None;
            }
            if args.iter().all(is_irrefutable) {
                Some(Disc::Ctor(ctor.name.to_string()))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Whether `case` dispatch optimizations (jump tables, decision trees) are on.
/// `ALM_NO_CASE_OPT=1` turns them off, falling back to a sequential if-chain.
fn case_opt_enabled() -> bool {
    std::env::var("ALM_NO_CASE_OPT").is_err()
}

/// A pattern that always matches — it binds variables but performs no test.
fn is_irrefutable(pattern: &can::Pattern) -> bool {
    use can::Pattern_::*;
    match &pattern.value {
        Anything | Var(_) | Unit | Record(_) => true,
        Alias(inner, _) => is_irrefutable(inner),
        Tuple(a, b, rest) => {
            is_irrefutable(a) && is_irrefutable(b) && rest.iter().all(is_irrefutable)
        }
        // A single-constructor union has no tag to test, so it matches on shape
        // alone as long as its arguments do.
        Ctor(_, _, ctor, args) if ctor.num_ctors <= 1 => args.iter().all(is_irrefutable),
        _ => false,
    }
}

fn pattern_tests(
    pattern: &can::Pattern,
    path: &str,
    tests: &mut Vec<String>,
    bindings: &mut Vec<(String, String)>,
) {
    use can::Pattern_::*;
    match &pattern.value {
        Anything | Unit => {}
        Var(name) => bindings.push((name.to_string(), path.to_string())),
        Alias(inner, name) => {
            bindings.push((name.value.to_string(), path.to_string()));
            pattern_tests(inner, path, tests, bindings);
        }
        // A Char scrutinee is a `String` object; its text is its `s` (see
        // `_Utils_chr`), compared against the literal's.
        Chr(c) => tests.push(format!("{}.s === {}", path, js_string(&c.to_string()))),
        Str(s) => tests.push(format!("{} === {}", path, js_string(s))),
        Int(n) => tests.push(format!("{} === {}", path, n)),
        Record(fields) => {
            for field in fields {
                bindings.push((
                    field.value.to_string(),
                    format!("{}.{}", path, field.value),
                ));
            }
        }
        Tuple(a, b, rest) => {
            pattern_tests(a, &format!("{}.a", path), tests, bindings);
            pattern_tests(b, &format!("{}.b", path), tests, bindings);
            if let Some(c) = rest.first() {
                pattern_tests(c, &format!("{}.c", path), tests, bindings);
            }
        }
        Ctor(home, _union, ctor, args) => {
            match (home.as_str(), ctor.name.as_str()) {
                ("Basics", "True") => tests.push(format!("{} === true", path)),
                ("Basics", "False") => tests.push(format!("{} === false", path)),
                _ => {
                    if ctor.num_ctors > 1 {
                        tests.push(format!("{}.$ === '{}'", path, ctor.name));
                    }
                }
            }
            for (i, arg) in args.iter().enumerate() {
                pattern_tests(arg, &format!("{}.{}", path, field_name(i)), tests, bindings);
            }
        }
        // Lists are unrolled (chunked), so head/tail are `_List_head`/`_List_tail`
        // calls rather than `.a`/`.b` field accesses. Each is guarded by the
        // preceding `.$ === '::'` test (via `&&` short-circuiting), so the helper
        // is only invoked on a non-empty node.
        List(items) => {
            let mut current = path.to_string();
            for item in items {
                tests.push(format!("{}.$ === '::'", current));
                pattern_tests(item, &format!("_List_head({})", current), tests, bindings);
                current = format!("_List_tail({})", current);
            }
            tests.push(format!("{}.$ === '[]'", current));
        }
        Cons(head, tail) => {
            tests.push(format!("{}.$ === '::'", path));
            pattern_tests(head, &format!("_List_head({})", path), tests, bindings);
            pattern_tests(tail, &format!("_List_tail({})", path), tests, bindings);
        }
    }
}

// PORT CONVERTERS — JS expressions converting between Elm values and the
// plain JS values that flow through ports, driven by the port's type.

/// Direction of a port converter: Elm value -> JS (`ToJs`) or JS -> Elm
/// (`FromJs`).
#[derive(Clone, Copy)]
enum PortDir {
    ToJs,
    FromJs,
}

fn js_converter(tipe: &can::Type, dir: PortDir) -> String {
    use can::Type::*;
    match tipe {
        Type(_, name, args) => match name.as_str() {
            "Int" | "Float" | "Bool" | "String" | "Char" | "Value" => "_Port_id".to_string(),
            "List" => {
                let inner = js_converter(&args[0], dir);
                match dir {
                    PortDir::ToJs => {
                        format!("function (l) {{ return _List_toArray(l).map({}); }}", inner)
                    }
                    PortDir::FromJs => {
                        format!("function (a) {{ return _List_fromArray(a.map({})); }}", inner)
                    }
                }
            }
            "Array" => {
                let inner = js_converter(&args[0], dir);
                match dir {
                    PortDir::ToJs => {
                        format!("function (a) {{ return _Array_toJsArray(a).map({}); }}", inner)
                    }
                    PortDir::FromJs => {
                        format!("function (a) {{ return _Array_fromJsArray(a.map({})); }}", inner)
                    }
                }
            }
            "Maybe" => {
                let inner = js_converter(&args[0], dir);
                match dir {
                    PortDir::ToJs => {
                        format!("function (m) {{ return m.$ === 'Just' ? ({})(m.a) : null; }}", inner)
                    }
                    PortDir::FromJs => format!(
                        "function (v) {{ return v === null || v === undefined ? $Maybe$Nothing : $Maybe$Just(({})(v)); }}",
                        inner
                    ),
                }
            }
            _ => "_Port_id".to_string(),
        },
        Unit => match dir {
            PortDir::ToJs => "function (_v) { return null; }".to_string(),
            PortDir::FromJs => "function (_v) { return _Utils_Tuple0; }".to_string(),
        },
        Record(fields, _) => {
            let parts: Vec<String> = fields
                .iter()
                .map(|(name, t)| format!("{}: ({})(r.{})", name, js_converter(t, dir), name))
                .collect();
            format!("function (r) {{ return {{ {} }}; }}", parts.join(", "))
        }
        Tuple(a, b, c) => match dir {
            PortDir::ToJs => {
                let mut parts = vec![
                    format!("({})(t.a)", js_converter(a, dir)),
                    format!("({})(t.b)", js_converter(b, dir)),
                ];
                if let Some(c) = c {
                    parts.push(format!("({})(t.c)", js_converter(c, dir)));
                }
                format!("function (t) {{ return [{}]; }}", parts.join(", "))
            }
            PortDir::FromJs => match c {
                None => format!(
                    "function (t) {{ return {{ $: '#2', a: ({})(t[0]), b: ({})(t[1]) }}; }}",
                    js_converter(a, dir),
                    js_converter(b, dir)
                ),
                Some(c) => format!(
                    "function (t) {{ return {{ $: '#3', a: ({})(t[0]), b: ({})(t[1]), c: ({})(t[2]) }}; }}",
                    js_converter(a, dir),
                    js_converter(b, dir),
                    js_converter(c, dir)
                ),
            },
        },
        _ => "_Port_id".to_string(),
    }
}

/// The `Json.Decode` decoder for flags of type `tipe`, as a JavaScript
/// expression: the one elm makes for a `main` of that type. None where the
/// flags need none (`()`, which takes whatever is given, and a type that
/// says nothing of them). `top`: `tipe` is the whole of the flags.
fn js_flags_decoder(tipe: &can::Type, top: bool) -> Option<String> {
    use can::Type::*;
    // Inside a type everything has a decoder.
    let inner = |t: &can::Type| js_flags_decoder(t, false).unwrap_or_else(|| "$Json$Decode$value".to_string());
    Some(match tipe {
        Type(_, name, args) => match (name.as_str(), args.first()) {
            ("String", _) => "$Json$Decode$string".to_string(),
            ("Int", _) => "$Json$Decode$int".to_string(),
            ("Float", _) => "$Json$Decode$float".to_string(),
            ("Bool", _) => "$Json$Decode$bool".to_string(),
            ("List", Some(item)) => format!("$Json$Decode$list({})", inner(item)),
            ("Array", Some(item)) => format!("$Json$Decode$array({})", inner(item)),
            ("Maybe", Some(item)) => format!("$Json$Decode$nullable({})", inner(item)),
            // A `Json.Decode.Value` is handed over as it came.
            _ if top => return None,
            _ => "$Json$Decode$value".to_string(),
        },
        Unit if top => return None,
        Unit => "$Json$Decode$_null(_Utils_Tuple0)".to_string(),
        Tuple(a, b, c) => {
            let mut items = vec![inner(a), inner(b)];
            if let Some(c) = c {
                items.push(inner(c));
            }
            format!("_Json_tuple([{}])", items.join(", "))
        }
        Record(fields, _) => {
            // elm's decoder asks for the fields from the last name to the
            // first, which is what its complaint about a missing one shows.
            let mut fields: Vec<&(Name, can::Type)> = fields.iter().collect();
            fields.sort_by(|a, b| b.0.as_str().cmp(a.0.as_str()));
            let names: Vec<String> = fields.iter().map(|(name, _)| js_string(name.as_str())).collect();
            let decoders: Vec<String> = fields.iter().map(|(_, t)| inner(t)).collect();
            format!("_Json_record([{}], [{}])", names.join(", "), decoders.join(", "))
        }
        _ if top => return None,
        _ => "$Json$Decode$value".to_string(),
    })
}

fn js_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        match c {
            '\'' => out.push_str("\\'"),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                write!(out, "\\u{{{:x}}}", c as u32).unwrap();
            }
            c => match crate::parse::decode_lone_surrogate(c) {
                // A smuggled lone surrogate: emit the raw UTF-16 code unit,
                // exactly as stock elm does (e.g. `'\uD800'`).
                Some(surrogate) => write!(out, "\\u{:04X}", surrogate).unwrap(),
                None => out.push(c),
            },
        }
    }
    out.push('\'');
    out
}

#[cfg(test)]
mod direct_call_tests {
    use super::{curried_def, push_with_direct_calls};

    fn rewrite(line: &str, own: Option<&str>, keep_columns: bool) -> String {
        let mut arities: crate::data::fxhash::FxHashMap<&str, u32> = Default::default();
        arities.insert("$M$add", 2);
        arities.insert("$M$three", 3);
        arities.insert("$M$twelve", 12);
        let mut out = String::new();
        push_with_direct_calls(&mut out, line, &arities, own, keep_columns);
        out
    }

    #[test]
    fn a_definition_says_its_arity() {
        assert_eq!(curried_def("var $M$add = F2(function add (a, b) { return a + b; });"), Some(("$M$add", 2)));
        assert_eq!(curried_def("var $M$big = F12(function (a) {"), Some(("$M$big", 12)));
        assert_eq!(curried_def("var $M$one = function one (a) { return a; };"), None);
        assert_eq!(curried_def("var $M$alias = $M$add;"), None);
        assert_eq!(curried_def("  var $M$add = F2(function (a, b) {"), None);
    }

    #[test]
    fn a_saturated_call_to_a_known_function_is_made_direct() {
        assert_eq!(rewrite("return A2($M$add, 1, A2($M$add, x, y));", None, false), "return $M$add.f(1, $M$add.f(x, y));");
        assert_eq!(rewrite("A3($M$three, a, b, c) + A12($M$twelve, a)", None, false), "$M$three.f(a, b, c) + $M$twelve.f(a)");
    }

    #[test]
    fn anything_else_is_left_as_written() {
        for line in [
            // Too few or too many arguments for the definition.
            "A3($M$add, 1, 2, 3)",
            "A2($M$three, 1, 2)",
            // Not a name this bundle defines, or not a bare name.
            "A2(f, 1, 2)",
            "A2($M$other, 1, 2)",
            "A2($M$add.g, 1, 2)",
            "A2($M$add(1), 2, 3)",
            // An identifier that only ends like the helper.
            "xA2($M$add, 1, 2)",
            "$A2($M$add, 1, 2)",
            // Text, not code.
            "var s = 'A2($M$add, 1, 2)';",
            "var s = 'it\\'s A2($M$add, 1, 2)';",
            "var s = \"A2($M$add, 1, 2)\";",
            "var s = 'a\\\\' + 'A2($M$add, 1, 2)';",
            "x; // A2($M$add, 1, 2)",
            "x; /* A2($M$add, 1, 2) */",
        ] {
            assert_eq!(rewrite(line, None, false), line);
        }
        // Code after a string is code again.
        assert_eq!(rewrite("f('A2(') + A2($M$add, 1, 2)", None, false), "f('A2(') + $M$add.f(1, 2)");
        assert_eq!(rewrite("f('\\\\') + A2($M$add, 1, 2)", None, false), "f('\\\\') + $M$add.f(1, 2)");
    }

    #[test]
    fn a_function_still_calls_itself_through_the_helper() {
        let line = "var $M$add = F2(function add (a, b) { return A2($M$add, a, A2($M$three, b)); });";
        assert_eq!(rewrite(line, Some("$M$add"), false), line);
        let line = "var $M$add = F2(function add (a, b) { return A2($M$add, a, A3($M$three, a, b, 1)); });";
        assert_eq!(
            rewrite(line, Some("$M$add"), false),
            "var $M$add = F2(function add (a, b) { return A2($M$add, a, $M$three.f(a, b, 1)); });"
        );
    }

    #[test]
    fn a_source_map_keeps_its_columns() {
        let line = "return A2($M$add, 1, A12($M$twelve, x)) + tail;";
        let kept = rewrite(line, None, true);
        assert_eq!(kept, "return $M$add.f(  1, $M$twelve.f(   x)) + tail;");
        assert_eq!(kept.len(), line.len());
        assert_eq!(kept.find("tail"), line.find("tail"));
    }
}
