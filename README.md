# alm

An [Elm](https://elm-lang.org/) compiler written in Rust with:

- improved compilation speed
- faster runtime execution
- source maps
- live hot module reload
- experimental wasm support
- experimental native compilation

## Install

Binaries for macOS, Linux and Windows are on the
[releases page](https://github.com/boxed/Alm/releases). `--target=native` is
macOS-only for now — the runtime's conservative GC finds its roots through
Darwin interfaces — so the Linux and Windows binaries compile `js` and
`wasm-gc`.

Or build it:

```sh
cargo build --release -p alm                        # all three targets
cargo build --release -p alm --no-default-features  # js and wasm-gc only
```

The default build needs LLVM 16 (`brew install llvm@16`, or `llvm-16-dev`) and
the pinned rustc that produces matching bitcode for the native runtime
(`rustup toolchain install 1.72.1`). Without `native` it needs neither — only a
Rust toolchain.

## Usage

```sh
alm make src/Main.elm --output=main.js
```

Flags:

- `--target=js|native|wasm-gc` — backend, default `js`
- `--source-maps` — write a `.map` beside the JS or WasmGC output
- `--report=json` — diagnostics as JSON, for editors
- `--docs=<file>` — write a package's `docs.json`
- `--optimize` — enforce elm's rule that no `Debug` call survives. The two
  code-size optimizations elm couples to that flag (shortening record field
  names, numbering constructor tags) are not implemented: alm's runtime reads
  those names directly.

Projects are discovered through `elm.json` (`source-directories`), and package
dependencies compile straight from the `~/.elm` cache — pure Elm packages need
no porting. In the browser or node:

```js
var app = Elm.Main.init({ node: mountPoint, flags: {...} });
app.ports.somePort.subscribe(function (value) { ... });
```

### Elm version

alm tracks **Elm 0.19.3**: that is the `elm-version` `alm init` writes and the
release its error messages link to. Three things differ from the official
compiler on purpose:

- **Older package caches still count.** alm never downloads, so besides
  `~/.elm/0.19.3/packages` it reads the caches 0.19.2 and 0.19.1 left behind,
  preferring the newest release that has a given package version. A project
  keeps building right after an upgrade, before elm 0.19.3 has fetched
  anything.
- **`elm-version` is not enforced.** elm refuses an application whose
  `elm-version` is not exactly its own; alm builds it whichever 0.19 release it
  names.
- **Elm 0.19.4 is a beta** and is not tracked.

### Live reload

`--live` serves the program, rebuilds on every source change, and swaps the new
build into the open page — keeping the running model when the new build still
agrees what a `Model` is.

```sh
alm make src/Main.elm --live --output=static/app.js
```

Adding `--output` also writes the bundle out, for when the page belongs to a
larger app (a Django template, a Vite entry) and only loads the bundle. That
bundle carries the live-reload client, so the embedding page hot-swaps without
knowing anything about alm, from whatever origin it is served on. It is a
development bundle — build without `--live` to ship. `--no-hot-reload` keeps the
rebuild-and-write but leaves the page alone, for apps with their own reloader.

## What works

- **The whole language** — including opaque types, extensible records,
  record-alias constructors, custom operators, value recursion through lambdas,
  layout-sensitive parsing, ports, and surrogate-pair escapes.
- **Hindley-Milner inference** ported from `Type/*.hs` — union-find unification,
  SCC-based generalization, rigid annotation variables, row-polymorphic records,
  `number`/`comparable`/`appendable`.
- **Exhaustiveness checking** (Maranget's algorithm) — missing branches are
  errors listing example patterns; redundant branches are rejected.
- **Byte-exact parse errors** — 89 differential fixtures against `elm make`,
  matching in plain text, in color, and as `--report=json`. The one deviation
  is malformed GLSL: alm reports `SHADER PROBLEM` too, but through a different
  third-party parser, so the embedded message differs. The fixtures were
  captured from elm 0.19.1 and carry 0.19.3's links; going by the two releases'
  sources that is all 0.19.3 changed in them, but they have not been captured
  again from a 0.19.3 binary.
- **Byte-exact type errors** — elm's pretty-printer ported, so the found and
  wanted types are laid out the same, differing parts marked, hint chosen from
  *how* they differ and wording from where the mismatch is. 41 of 42 fixtures
  match; the exception is the self-referential type, where alm blames the
  unification and elm reports `INFINITE TYPE` against the binding. An operator
  used as a value is reported the 0.19.3 way, as `This (+) operator is a:`.
- **elm's color rules** — same palette, and piped output stays plain under the
  same "is stderr a terminal" test. `NO_COLOR`/`CLICOLOR_FORCE` are honored too,
  which elm does not do.
- **Multi-module and package builds** — dependency-ordered against module
  interfaces; pure packages compile from their published sources;
  `Elm.Kernel.*` imports resolve to runtime shims.
- **The Elm Architecture** — virtual DOM with keyed/lazy nodes and SVG,
  decoder-based events, all four `Browser` program types, `Platform.worker`,
  ports, a CPS task scheduler, and the Http/Time/Random/Dom/Events/Navigation
  subscriptions.
- **Three backends** — JavaScript in Elm kernel style, native via LLVM (with its
  own garbage collector), and WebAssembly (a from-scratch WasmGC code
  generator). Self tail calls compile to constant-stack loops.
- **Decision-tree pattern matching** — a `case` tests each sub-path of the
  scrutinee once and shares common prefixes, jump-tabling dense constructor
  nodes (`switch` on JS, `br_table` on wasm-gc, LLVM switch on native) and
  emitting a branch reached from several leaves once, as a shared join point.
- **The standard library** — every value of every module `elm/core`,
  `elm/json`, `elm/html`, `elm/virtual-dom`, `elm/browser`, `elm/url`,
  `elm/time`, `elm/random`, `elm/file`, `elm/bytes`, `elm/parser`, `elm/regex`,
  `elm/http`, `elm/svg` and `elm/project-metadata-utils` publish compiles at its
  published type, as does `elm-explorations/test`, `markdown`, `benchmark`,
  `linear-algebra` and `webgl`. Markdown renders through the same `marked` build
  elm vendors, so its HTML is identical.
- **WebGL** — GLSL `[glsl|…|]` shaders are parsed and type-checked, and the
  rendering kernel is real: `WebGL.toHtml` compiles and links shaders, uploads
  buffers, sets uniforms and draws, and `WebGL.Texture.load` uploads images to
  the GPU. Verified pixel-exact in a headless browser.
- **Cross-backend parity** — a differential suite runs the same programs through
  all three backends and checks their output agrees. That covers `elm/bytes` and
  outgoing ports with any port-legal payload; on wasm-gc, where the host
  boundary is a JSON string rather than a live JS value, a type-directed encoder
  converts the payload before it crosses.

## Effect managers

Unlike stock elm — which restricts `effect module` to the `@elm` organization —
alm compiles and runs **user-defined effect modules**. `command`/`subscription`
build effect leaves, each manager becomes a stateful process with a mailbox, and
`Platform.sendToApp`/`sendToSelf` plus `Process.spawn`/`kill` are wired up,
mirroring elm's `_Platform` protocol. This runs on all three backends:
JavaScript (on alm's CPS task model), native (on the reified-task interpreter),
and WasmGC (on a monomorphized raw-wasm port of the protocol).

`Time`, `Random`, and `Http` are themselves real effect modules, not
special-cased runtime effects. They compile from bundled `effect module`
sources, so `Time.every` and `Http.track` are genuine subscriptions and
`Random.generate`/`Http.request`/`Http.cancel` genuine commands, routed through
the same protocol on every backend. Their pure helpers (calendar math, PCG
generators, request builders) stay as backend intrinsics behind `Elm.Kernel.*`.
Dropping a `Time.every` subscription or cancelling a tracked request
`Process.kill`s the underlying timer or request.

## Benchmarks

Compile speed, measured by `compile-bench/run.py` on Apple Silicon, median of 5
runs. Every workload is public and pinned:
[exosphere](https://gitlab.com/exosphere/exosphere) at `be3d7114` is 59k lines
over 212 modules and 58 packages. The elm column is 0.19.1, the release these
were measured against; 0.19.2 and 0.19.3 both changed elm's build speed, so it
is due a fresh measurement.

| exosphere | elm 0.19.1 | alm-js | alm-wasm |
|---|---|---|---|
| full (build cache cleared) | 1507 ms | **106 ms** | 319 ms |
| incremental (one module edited) | 165 ms | **27 ms** | 257 ms |
| no-op (nothing changed at all) | 168 ms | **7 ms** | **7 ms** |

A full JavaScript build is 14x faster than elm's, an incremental one 6.1x and a
no-op 24x. Modules are compiled in parallel on up to eight threads (`ALM_JOBS=n`
to choose), each starting as soon as the ones it imports have type checked,
without waiting for their code to be generated. That is not the whole of it: on
a single thread (`ALM_JOBS=1`) the same full build takes 330 ms, still 4.6x
faster than elm's.

The incremental figure tracks the size of what you edit and how much depends on
it, so smaller projects go further:

| incremental | elm 0.19.1 | alm-js | |
|---|---|---|---|
| terezka/elm-charts | 90 ms | **13 ms** | 6.9x |
| ianmackenzie/elm-geometry | 102 ms | **20 ms** | 5.1x |
| data-viz-lab/elm-chart-builder | 103 ms | **19 ms** | 5.4x |
| exosphere (59k lines) | 170 ms | **27 ms** | 6.3x |

elm's no-op costs about what its incremental build does — 166 ms against 170 ms
on exosphere — so with the official compiler a save that changed nothing pays
nearly the full price.

Most of the single-thread gain is in the type checker. A type with no
variables in it — which is nearly every type a module imports — is kept once per
build and compared by identity, where it used to be copied into each module
that mentioned it and compared field by field. An alias such as `Model` is
expanded once per module and shared by every annotation that names it, rather
than copied out for each. A cached interface is stored the same way, as a table
of its distinct types.

A full wasm-gc build of exosphere is 4.7x faster than elm's JavaScript one. Its
incremental build is the one figure here that elm wins: after the front end
(which runs on the same threads as for JavaScript, and reuses the cached type
checker output) there is still the whole program to specialize and emit, and
that is 220 of the 257 ms. Specializations are named by an id for their type
rather than by the type spelled out, which is most of how that came down from
1133 ms.

The native target has no elm counterpart to measure against. Two libraries,
each with a `main` that pulls in every module:

| native | full | incremental | no-op |
|---|---|---|---|
| terezka/elm-charts | 487 ms | 472 ms | 5 ms |
| terezka/elm-charts `--dev` | 205 ms | 159 ms | 5 ms |
| ianmackenzie/elm-geometry | 778 ms | 762 ms | 7 ms |
| ianmackenzie/elm-geometry `--dev` | 260 ms | 198 ms | 7 ms |

Nearly all of a native build is LLVM and the linker. Optimization runs over the
whole program on one thread; turning the result into machine code is then shared
between up to four, each writing an object file for its share of the functions
(`ALM_NATIVE_UNITS=n` to choose, `1` for a single object). Every function
compiles to the same instructions either way. `--dev` skips the optimizer.

Bundle sizes for exosphere, pre-minification: alm 3591 KB, elm dev 3312 KB, elm
`--optimize` 3093 KB — 8% larger than elm's development build here. On a smaller
codebase alm comes out well under elm, since tree-shaking the hand-written
runtime kernel is worth a fixed amount that counts for less the more application
code there is.

## Incremental builds

alm's cache lives in `.alm-stuff` (self-ignoring, safe to delete). A module is
reused when its source *and* every interface it was checked against are
unchanged, and an untouched file is recognized by its timestamp and length, so
it is never read or parsed at all. A build whose sources all still match — same
compiler, `elm.json`, target and options, and the output file still as that
build left it — is skipped outright rather than redone.

The JavaScript target reuses a module whole: interface, generated code, exports.
wasm-gc and native cannot, because monomorphization is whole-program and reads
every module's AST; they cache the type checker's output instead and rebuild the
AST from source each time, on the same threads a JavaScript build uses. That is
why their incremental builds stay well above alm-js — the work left is
monomorphization and code generation, and neither is per module. Native gains
least of all, since LLVM dominates its build. It also keeps the runtime library
every program is linked with in `.alm-stuff/native` (23 MB), rather than writing
it out for each build.

The cache is invalidated by the compiler binary itself, so it cannot survive a
change to alm. An incremental build is byte-for-byte what a full build produces,
held by differential tests for both JavaScript and wasm. `ALM_NO_CACHE=1` turns
it off; `ALM_TIMING=1` breaks a compile down by phase and reports how many
modules the cache reused.

### Runtime

How fast the compiled program runs, measured by `compute-bench/run.mjs` on Apple
Silicon with node 23: 34 programs without a DOM, each one `Int -> Int` compiled
from the same source by `elm make --optimize` (0.19.2) and by alm for each of
its targets, with the four results checked to agree. Figures are the median of
25 calls after 10 to warm up, the better of two such runs; the fastest in each
row is bold.

| workload | elm | alm-js | alm-wasm | alm-native |
|---|---|---|---|---|
| fib 35 | 47.1 ms | 46.9 ms | 47.4 ms | **25.8 ms** |
| binary-trees d14×60 | 8.5 ms | 9.0 ms | **6.7 ms** | 13.6 ms |
| list map 1M | 25.8 ms | 10.3 ms | **1.89 ms** | 2.72 ms |
| list filter 1M | 22.7 ms | 8.0 ms | **2.34 ms** | 3.7 ms |
| list fold 1M | 13.5 ms | 8.4 ms | 4.3 ms | **3.7 ms** |
| Dict 100k build+get | 45.2 ms | 28.8 ms | **16.2 ms** | 30.9 ms |
| mandelbrot 400² | 5.8 ms | **5.6 ms** | **5.6 ms** | 6.2 ms |
| sort 100k ints | 25.4 ms | 9.0 ms | 8.1 ms | **6.2 ms** |
| float-list sum 1M | 59.4 ms | 22.1 ms | **2.97 ms** | 9.6 ms |
| list cons + match 500k | 22.4 ms | 20.2 ms | 8.2 ms | **7.7 ms** |
| list recursion 1k×500 | 8.3 ms | **5.6 ms** | 9.2 ms | 8.3 ms |
| list append 300k | 21.8 ms | 6.3 ms | 9.0 ms | **5.4 ms** |
| list of records 300k | 32.8 ms | 9.4 ms | 9.6 ms | **8.3 ms** |
| list of strings 200k | 23.2 ms | 12.7 ms | **7.0 ms** | 8.5 ms |
| list foldr cons 500k | 25.9 ms | 10.6 ms | **4.4 ms** | 7.8 ms |
| list zip/unzip 300k | 74.5 ms | 33.9 ms | 25.6 ms | **9.9 ms** |
| list sortBy 100k | 74.0 ms | 44.0 ms | 25.6 ms | **23.3 ms** |
| list search 1k×2000 | 56.8 ms | **11.4 ms** | 15.4 ms | 23.1 ms |
| list take/drop 300k | 16.1 ms | 4.3 ms | **1.91 ms** | 3.9 ms |
| list named fns 500k | 41.3 ms | 15.6 ms | 15.4 ms | **5.7 ms** |
| list filterMap 500k | 36.5 ms | 7.8 ms | 7.5 ms | **4.5 ms** |
| list of lists 500k | 18.4 ms | 8.2 ms | 5.4 ms | **2.24 ms** |
| strings 50k | 22.7 ms | 19.8 ms | **18.8 ms** | 27.7 ms |
| string scanner 20k | 97.1 ms | 72.1 ms | **47.1 ms** | 61.1 ms |
| Dict String 100k | 82.4 ms | 76.5 ms | 87.4 ms | **75.5 ms** |
| Set 50k | 118.8 ms | 91.2 ms | 51.7 ms | **47.8 ms** |
| Array 200k | 84.3 ms | 82.0 ms | 53.9 ms | **41.1 ms** |
| interpreter d12×300 | 1.82 ms | 1.75 ms | **1.11 ms** | 1.91 ms |
| records 5k×200 | 117.0 ms | 19.6 ms | **11.1 ms** | 33.1 ms |
| closures 300k | 54.6 ms | 52.1 ms | 57.2 ms | **49.3 ms** |
| Maybe/Result 500k | 49.6 ms | **16.1 ms** | 41.6 ms | 39.6 ms |
| update loop 200k | 76.9 ms | 15.2 ms | **11.0 ms** | 22.8 ms |
| Json 20k | 37.5 ms | **29.8 ms** | 64.3 ms | 54.9 ms |
| queens 9 | 2.12 ms | 0.98 ms | 1.54 ms | **0.78 ms** |

Against elm's JavaScript, alm's JavaScript is faster on 33 of the 34 (1.99x as a
geometric mean), its wasm-gc on 29 (2.69x) and its native code on 28 (2.57x).

Most of that is `List`. alm keeps a list as chunks of a dense array where elm
has a cell per element, so the kernels (`map`, `filter`, `foldl`, `append`,
`sort`, `take`, ...) run over arrays, and on wasm-gc a `List Int` or
`List Float` holds its numbers unboxed. `fib` and `binary-trees`, which touch
no list, come out the same as elm's on JavaScript, as they should: it is the
same code.

The same choice makes walking a list by hand the hard case: the `rest` of
`x :: rest` is not a pointer that is already there, as it is in elm, but a view
of the remainder of a chunk. So a function that walks a list is compiled to do
it without one. It holds the list as a cursor, a chunk and an index, and only
makes the view where the list is wanted as a value (JavaScript and native). And
`x :: f rest`, where `f` is the function itself and nothing is left to do after
it, is a loop that fills the chunk the result will be, not a call (all three):
the textbook `map`, written by hand, runs in constant stack, so on a list of a
million elements it returns where elm's overflows. `list recursion` is that
`map`, a `filter` and a `sum`: 1.5x elm on JavaScript, level with it in native
code, and a tenth slower on wasm-gc.

The last twelve rows are what a program does when it is not walking a list, and
there the gap is narrower (1.7x on JavaScript, 1.8x on wasm-gc, 1.6x in native
code). Records are where it is widest: a record update is an object spread on
JavaScript, where elm copies the fields in a loop, and a struct copy on
wasm-gc, which is most of `records` and of `update loop` (a model, a message,
an `update`). `Dict`, `Set` and `Array`
are trees on every target, a `Char` on JavaScript is one shared object and not
one made at each read, and a pipeline stage `x |> f a` is the call `f a x`.
`Dict String` and `closures` are level with elm on every target: the time goes
to what both compilers do the same way, comparing strings and calling a
closure.

`Json` is the row alm loses outside JavaScript. There the runtime parses the
text itself, where both JavaScript targets hand it to the engine's
`JSON.parse`, and each step of a decoder allocates its result.

Native code is the youngest of the three. Every value is still a boxed word
that the runtime library understands, but less of a program goes through the
library than did: arithmetic the checker typed as `Float` is done on doubles
(`mandelbrot`, which took 52 ms), a field of a record whose type is known is
read from its place, a pair made only to be matched is never made, kernel
functions are called directly, and the collector collects often when little is
alive, so that a program with short-lived data stays in memory the processor
has at hand. What remains is allocation: `binary-trees` and `strings` are
slower than elm's JavaScript, whose collector moves what survives and allocates
by bumping a pointer through a nursery.

Each figure comes from a process of its own, started with a heap that has held
a couple of million objects. That last part is for elm's benefit: in a process
that has allocated nothing yet, V8 collects far more eagerly and elm's
`list map 1M` takes 103 ms rather than 33.

## Validation

`tests/browser/run.sh` compiles two test apps with alm **and** the official
compiler and drives both through the identical harness in headless Chrome:

- `Browser.element`: 37 assertions — keyed diffing preserving DOM node identity
  across reorder/insert/remove, controlled inputs, checkbox change events, form
  submit with preventDefault, stopPropagation, `Html.Events.custom` flags,
  conditional subtrees, style/class/property patching, SVG namespaces,
  `Html.map`, `Html.Lazy`, both port directions, async tasks.
- `Browser.application` (over http, real History API): 12 assertions — link
  interception, `pushUrl`, `history.back()`/popstate routing, document titles,
  URL bar state.

alm and elm 0.19.1 both pass 49/49.

Runtime output on production code (string and number formatting, Json decoding
pipelines, Round, `Debug.toString`) is byte-identical between the two compilers
— see `examples/dryft-compare-test.elm.txt`.

## Layout

```
crates/compiler/src/
  parse/         Parse/*.hs        recursive descent, layout-aware
  ast/           AST/Source.hs, AST/Canonical.hs
  canonicalize/  Canonicalize/*.hs names, binop precedence, aliases, SCC
  typecheck/     Type/*.hs         union-find HM inference
  nitpick.rs     Nitpick/PatternMatches.hs   exhaustiveness
  generate/      Generate/*.hs     code generation + runtime kernels:
                                   runtime.js (JS), native.rs +
                                   native_runtime.rs (LLVM native),
                                   wasmgc.rs (WasmGC), sourcemap.rs
  interface.rs   Elm/Interface.hs  module interfaces
  project.rs     builder/          elm.json, module discovery, packages
  builtins.rs                      core library signatures (parsed by alm)
crates/alm/                        the `alm make` CLI
```

A reference checkout of the Haskell sources is expected at `../alm-reference`
for module-by-module comparison.
