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
| full (build cache cleared) | 1507 ms | **106 ms** | 218 ms |
| incremental (one module edited) | 165 ms | **27 ms** | 171 ms |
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

A full wasm-gc build of exosphere is 6.9x faster than elm's JavaScript one. Its
incremental build is level with elm's, the one figure here alm does not win:
after the front end (which runs on the same threads as for JavaScript, and
reuses the cached type checker output) there is still the whole program to
specialize and emit, and that is about 120 of the 171 ms. Specializations are
named by an id for their type rather than by the type spelled out, which is
most of how that came down from 1133 ms.

The rest came from compiling a function once for all the types its code cannot
tell apart. `Element.row` is used at every message type a program has, and each
use was a copy of it, and of everything it calls, that differed from the others
only in the name of a type the code never looks at: exosphere was 9,861
functions from 2,879 written ones. A value whose type is a variable where the
function is written is only handed on, kept or compared with `==`, which is the
same code for every custom type, `()` and `Never`, so those share one instance.
Numbers, characters and strings keep an instance each, as before, and so does
each shape of list, tuple, record and function: those are what is kept unboxed
or laid out by type, so nothing that runs changes. That made it 4,123 functions and took the module
from 3.2 MB to 1.5, the full build from 370 ms to 218 and the incremental one
from 310 to 171. `Debug.toString` is the one thing compiled from the type of
what it is given: a function that asks it for a value of a type it was handed
is still compiled once for each, and so is whatever hands it one.
`ALM_NO_SHARE=1` compiles every instance for itself.

`compile-bench/check.py` builds every project of this benchmark for every
target and has the engine validate what comes out; `make check` runs it.

The native target has no elm counterpart to measure against. Two libraries,
each as the source of a project whose `main` mentions every function the
library exposes; the incremental build is after a change to one function in
one of the library's modules:

| native | full | incremental | no-op |
|---|---|---|---|
| terezka/elm-charts | 272 ms | 81 ms | 6 ms |
| terezka/elm-charts `--dev` | 148 ms | 62 ms | 6 ms |
| ianmackenzie/elm-geometry | 546 ms | 85 ms | 6 ms |
| ianmackenzie/elm-geometry `--dev` | 229 ms | 70 ms | 6 ms |

The incremental figure is the median over changes in three places, and how
long one takes goes by the size of the object it lands in: 72 to 105 ms for
elm-charts and 82 to 92 for elm-geometry, optimized.

Only what `main` comes to is compiled: a function or a top-level value that
nothing reachable from `main` mentions is left out before any code is
generated, as elm leaves it out of its JavaScript, and a value left out is
not worked out when the program starts either. A library is mostly imported
whole and used in part, and the part is what it costs: the same two projects
with a `main` that imports the libraries and uses nothing of them build in 93
and 107 ms, where they took 352 and 554 (`ALM_KEEP_UNREACHED` for everything).

Nearly all of a native build is LLVM and the linker. The program is cut into
objects of a few dozen functions each (42 for elm-charts, 121 for elm-geometry),
and each is generated, optimized and turned into machine code by itself, on up
to eight threads (`ALM_JOBS`). `--dev` skips the optimizer.

An object is compiled once for as long as what it was compiled from stays the
same. It is kept in `.alm-stuff` under a hash of exactly that: the code of its
own functions, and of each function elsewhere that it calls, how many
arguments it takes and which of them as unboxed Floats, which is all a call is
compiled against. For that to be worth anything a change has to leave the
other objects as they were, so:

- Where one object ends and the next begins is decided by the names of the
  definitions there, and not by how much of the program came before: a
  function that grows moves the ends of its own object at most. (The objects
  used to be eight equal shares, and all of them shifted.)
- No object is much larger than the rest, since the one a change lands in is
  compiled again whole: one that comes out more than a quarter over the size
  aimed for is cut again by the same rule. It was twice that size, and a
  change in such an object took the compiler a fifth to a quarter more work.
- A lambda and a temporary are numbered within the definition they are in, not
  through the program, so a new one renames nothing outside it.
- What starts the program, and so depends on all of it, is an object of its
  own, compiled every time and next to nothing.

After a change to one function that is two objects to compile, the function's
and the one that starts the program; a change that only moves lines compiles
the second alone, and one undone compiles nothing, since the objects it
replaced are still there (up to 64 MB of those that the last build did not
use). An incremental build compiled every object each time before that, which
was most of a full build.

What is left of an incremental build is the front end, some 20 ms of
compiling, and the linker, 27 ms of which 16 are what Apple's linker takes to
link an empty C program. It was 45 ms:

- The linker is run as `cc` would run it but without `cc`, which took 12 ms
  to work that out each time (`ALM_LINK_WITH_CC` for the old way).
- The regex engine behind elm/regex, 3.5 MB to read and 1.7 MB of every
  executable, is linked into the programs that name a regex, and a stand-in of
  five empty functions into the others.
- What a program does not come to of the runtime is left out by the linker
  (`-dead_strip`, on macOS; `ALM_NO_DEAD_STRIP`).
- The runtime library's 324 members are in order of size, the largest last.
  The linker reads them on several threads, and with the few large ones side
  by side at the front, where rustc put them, one thread had most of the work.

An executable is smaller for the same three reasons and one more: a program
that prints a line was 5.1 MB and is 0.7 MB, and it starts in 16 million
instructions where it took 22 million (an empty C program takes 11 to 13), a
regex having been compiled at every start for `Regex.never`. The one more is
that the runtime makes the kernel functions into values, `List.map` to hand
to something, as a program starts, and now the ones the program names: each
object asks for those it reads. It made all thousand of them, in one function
that named every kernel, so every executable had every kernel, at 1.4 MB.
What remains is the event loop, the collector, and Rust's standard library
for formatting and for naming the frames of a crash.

A function is optimized without sight of the functions in the other objects.
That costs the benchmarks under [Runtime](#runtime) nothing that can be
measured: with every definition in an object of its own they execute 0.2% more
instructions than as one module. `ALM_NATIVE_UNITS=n` cuts a program into
about `n` objects, `1` for a single module. How a program is cut depends on
the program and not on the machine, so it compiles to the same code wherever
it is built.

Full builds of the two libraries, every definition in them compiled, took 487
and 778 ms before the work on how fast native programs run, and 1291 and
2693 ms after it: arithmetic, a field read or an allocation done where it
stands is more for LLVM to optimize than a call to the library. Besides the
threads, this is what brought that back:

- Reading a Float out of a value is a small function until the optimizer is
  done, and is put in place after it, where it used to be two in five of the
  blocks elm-geometry gave the optimizer to go over. The optimizer is told the
  reading depends on the value and nothing else, so it makes one of two
  readings of the same value: a quarter of them in elm-geometry.
- The values a program has one of (a string literal, a constructor without
  arguments, a function passed around) are made when it starts, not each where
  it is first come to behind a test of whether it had been.
- A call of a function that is a value goes through a few instructions the
  object has once, which end by jumping to the function, where it used to be
  a dozen instructions wherever there was such a call: a thousand places in
  elm-charts.
- Each thread generates the LLVM code of its own object. The whole program
  used to be generated first, written out and read back by every thread, which
  was half of what a thread did in a `--dev` build.

What is left is mostly LLVM turning instructions into machine code, three
fifths of an optimized build, and that takes as long as there are instructions.
Its quicker instruction selector takes a fifth off it and is not used: the
programs it compiles run up to a fifth more instructions.

Bundle sizes for exosphere, pre-minification: alm 2359 KB, elm dev 3312 KB, elm
`--optimize` 3093 KB. A bundle publishes its entry module's `main` and holds
what that comes to, of the program as of the hand-written runtime kernel, which
is what elm's holds. (Every definition of every module used to be published,
`Elm.Module.name`, which kept all of them: that bundle was 3591 KB, and a
top-level value nothing used was still worked out as the page loaded.
`ALM_KEEP_UNREACHED` publishes them as before.)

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
| fib 35 | 46.7 ms | 46.9 ms | 46.2 ms | **18.2 ms** |
| binary-trees d14×60 | 8.3 ms | 8.8 ms | **6.5 ms** | 7.5 ms |
| list map 1M | 25.7 ms | 10.3 ms | **1.82 ms** | 2.40 ms |
| list filter 1M | 22.3 ms | 7.1 ms | **2.32 ms** | 3.4 ms |
| list fold 1M | 13.2 ms | 7.6 ms | **4.3 ms** | 4.6 ms |
| Dict 100k build+get | 44.6 ms | 28.6 ms | **15.7 ms** | 29.5 ms |
| mandelbrot 400² | 5.8 ms | 5.6 ms | 5.4 ms | **5.2 ms** |
| sort 100k ints | 24.8 ms | 9.1 ms | 7.8 ms | **7.0 ms** |
| float-list sum 1M | 56.0 ms | 22.1 ms | **3.1 ms** | 9.2 ms |
| list cons + match 500k | 22.2 ms | 13.6 ms | 8.1 ms | **7.0 ms** |
| list recursion 1k×500 | 8.2 ms | **5.4 ms** | 7.8 ms | 5.6 ms |
| list append 300k | 21.0 ms | 6.0 ms | 8.7 ms | **4.2 ms** |
| list of records 300k | 28.8 ms | 9.8 ms | 9.3 ms | **5.7 ms** |
| list of strings 200k | 20.0 ms | 13.0 ms | 8.8 ms | **5.5 ms** |
| list foldr cons 500k | 21.3 ms | 10.6 ms | **4.3 ms** | 7.1 ms |
| list zip/unzip 300k | 61.2 ms | 33.5 ms | 27.0 ms | **9.3 ms** |
| list sortBy 100k | 69.8 ms | 43.7 ms | 25.3 ms | **22.9 ms** |
| list search 1k×2000 | 56.2 ms | 10.8 ms | **5.3 ms** | 10.1 ms |
| list take/drop 300k | 16.1 ms | 4.3 ms | **1.81 ms** | 2.75 ms |
| list named fns 500k | 41.7 ms | 13.1 ms | 10.1 ms | **3.6 ms** |
| list filterMap 500k | 32.9 ms | 7.8 ms | 7.7 ms | **4.2 ms** |
| list of lists 500k | 18.3 ms | 7.8 ms | 5.2 ms | **1.86 ms** |
| strings 50k | 22.6 ms | 19.7 ms | 19.8 ms | **11.4 ms** |
| string scanner 20k | 95.8 ms | 71.4 ms | **46.7 ms** | 51.3 ms |
| Dict String 100k | 81.1 ms | 63.8 ms | 70.7 ms | **53.2 ms** |
| Set 50k | 120.0 ms | 91.1 ms | 50.9 ms | **42.3 ms** |
| Array 200k | 84.0 ms | 80.0 ms | 52.9 ms | **39.5 ms** |
| interpreter d12×300 | 1.84 ms | 0.96 ms | **0.92 ms** | 0.95 ms |
| records 5k×200 | 113.4 ms | 19.5 ms | **10.9 ms** | 14.7 ms |
| closures 300k | 53.9 ms | 22.8 ms | 23.3 ms | **13.9 ms** |
| Maybe/Result 500k | 38.5 ms | **2.1 ms** | 7.5 ms | 3.5 ms |
| update loop 200k | 76.8 ms | 18.0 ms | **10.9 ms** | 11.9 ms |
| Json 20k | 37.0 ms | 28.1 ms | 27.7 ms | **20.3 ms** |
| queens 9 | 2.01 ms | 0.94 ms | 1.47 ms | **0.83 ms** |

Against elm's JavaScript, alm's JavaScript is faster on 32 of the 34 (2.18x as a
geometric mean), and its wasm-gc and its native code on all of them (3.04x and
3.62x).
A native figure is the time of the whole program less that of one that does
nothing, both the least of a dozen runs and, for a program of a few
milliseconds, of fifty with the two run turn about: against a floor taken
minutes apart, `queens` read 0.8 ms one day and 1.7 the next.

Most of that is `List`. alm keeps a list as chunks of a dense array where elm
has a cell per element, so the kernels (`map`, `filter`, `foldl`, `append`,
`sort`, `take`, ...) run over arrays, and on wasm-gc a `List Int` or
`List Float` holds its numbers unboxed. `fib` and `binary-trees`, which touch
no list, come out the same as elm's on JavaScript, as they should: it is the
same code.

The same choice makes walking a list by hand the hard case: the `rest` of
`x :: rest` is not a pointer that is already there, as it is in elm, but a view
of the remainder of a chunk. So a function that walks a list is compiled to do
it without one. It holds the list as a cursor, a chunk and a place in it, and
only makes the view where the list is wanted as a value (JavaScript and native;
in native code the place is the address of the element, which is read and
stepped past without the runtime library). And
`x :: f rest`, where `f` is the function itself and nothing is left to do after
it, is a loop that fills the chunk the result will be, not a call (all three):
the textbook `map`, written by hand, runs in constant stack, so on a list of a
million elements it returns where elm's overflows. `list recursion` is that
`map`, a `filter` and a `sum`: 1.5x elm on JavaScript, 1.4x in native code, and
level with it on wasm-gc, which has no cursor yet. There a closure called in a
function that calls itself is called where the call is written, and not through
the runtime's one helper for every such call.

The last twelve rows are what a program does when it is not walking a list, and
there the gap is the same on JavaScript and narrower elsewhere (2.2x on
JavaScript, 2.4x on wasm-gc, 3.0x in native code). Records are where it is widest: a record update is an object spread on
JavaScript, where elm copies the fields in a loop, and a struct copy on
wasm-gc, which is most of `records` and of `update loop` (a model, a message,
an `update`). `Dict`, `Set` and `Array`
are trees on every target, a `Char` on JavaScript is one shared object and not
one made at each read, and a pipeline stage `x |> f a` is the call `f a x`.
`Dict.update` walks the tree once where the function it is given keeps a value
(counting, which is most of what it is used for); looking the key up and then
putting it in compared the key with every node on the way down twice, and in
`Dict String` comparing is the cost (1.3x elm on JavaScript, 1.15x on wasm-gc,
1.5x in native code).

A function given some of its arguments, `scale 2 3`, and two functions joined,
`f >> g`, are each written as the one function they are (`\x -> g (f x)`, its
calls by name) on JavaScript and wasm-gc, where each was a closure the runtime
built an argument at a time and called through another. What the function is
given is still worked out once, where it is written. `closures`, level with elm
before, is 2.4x on both. Native code calls a function value
itself when the value is a function that has captured nothing and is given all
its arguments, and makes the closure of `add 1` without applying anything. A
chain of `>>` and `<<` is one function there too, where it was the runtime's
`composeR` holding two function values and calling each through the general
call, and a list literal's elements are copied once, into the object that is
the list's backing, where they went through two vectors on the way: `closures`
in native code went from 26.9 ms to 13.9, 3.9x elm.

On wasm-gc a definition without parameters is worked out at its first use and
kept. It was worked out at every use: a table made by `Dict.fromList` was
built again by each lookup in it, where JavaScript and native code build it
when the program starts. And a function that does work before it gives back a
function, `mk a = let t = work a in \b -> t + b`, keeps the one parameter it
is written with, so that `mk 20000` does the work once and what it gives back
can be called any number of times, as on the other two targets. It had a
parameter for every arrow of its type, and the work was done at each call of
the function it returned (and a crash in it came then, or never); a definition
such as `clean = Regex.replace (Regex.fromString "\\W+" |> …) …` compiled its
regular expression at every call. A function whose body costs nothing to work
out again (`total = List.map price >> List.sum`) still gets every parameter
its type has, and is called by name. In a program of 59k lines, 21 functions
are of the first kind.

`Json` was the row alm lost outside JavaScript, where the runtime parses the
text itself and both JavaScript targets hand it to the engine's `JSON.parse`.
A JSON value there is now the Elm value it is (a string is the `String`, a
number the `Int` or `Float`) or an array or object of such, read from the text
in one pass with the keys of its objects shared; a decoder returns what it
decoded and not a `Result` of it at every step, and an error is only made when
it is the outcome. That took wasm-gc from 64 ms to 28 and native code from 55
to 23.

Native code is the youngest of the three. Every value is still a boxed word
that the runtime library understands, but less of a program goes through the
library than did: arithmetic the checker typed as `Float` is done on doubles
(`mandelbrot`, which took 52 ms), a field of a record whose type is known is
read from its place, a constructor is tested and its arguments read where they
are, a pair made only to be matched is never made, kernel functions are called
directly, and the collector collects often when little is alive, so that a
program with short-lived data stays in memory the processor has at hand.
Allocation was what remained, and is most of what this table gained last: a
constructor, a tuple or a string is one allocation written in place
(`binary-trees` went from 13.6 ms to 7.7, `strings` from 27.7 to 11.9), a run
of `++` makes its string once, and a short string is searched for without the
set-up a long one earns.

What it gained last is in loops of numbers. A top-level number written out
(`maxIter = 100`) is that number where it is used. Arithmetic the checker typed
as `Int` still asks its operands what they are, but the answer it does not
expect is out of the way (`fib` went from 25.9 ms to 18.2), and a loop's
counter, which is an Int every time round if it is the first time, is asked
once, where the loop is entered. A function of Floats is entered on doubles by
a call that names it. And a loop's new Floats are finished together, after
everything that reads the old ones. That last is `mandelbrot`, where a turn of
the loop waits on the turn before: made any earlier, the new `zr` is made
beside the old and copied over it, and the copy is a fourth step in a wait of
three. It took 7.1 ms and takes 5.3. The same program in Rust
(`compute-bench/baseline.py`) takes 6.4 ms from `rustc -O` as the Elm is
written, with that copy, and 5.2 with the two lines the other way round.

Then records, and searching a list. A record was a list of names and values
that the library made and looked each field up in. It is now its values, in
order of name, behind a pointer to the names of its type, which every record of
that type shares. Code that knows the type makes one, copies one with some
fields new and reads a field where it is, having asked once, for the code that
follows, whether the record points to those names (one the runtime made, a URL
say, is given them then); and the room for it is taken from the collector's
current block without a call. `records` went from 30.1 ms to 15.2,
`update loop` from 16.4 to 13.5 and `list of records` from 8.6 to 5.8. The
kernels that call a function on every element (`map`, `filter`, `any`,
`foldl`, ...) find out once what the function is and how it is called, and
those that compare (`member`, `maximum`) compare two Ints as the words they
are: `list search` went from 19.9 ms to 10.3 and `list map` from 3.5 to 2.4.

Then `Maybe` and `Result`. A chain like
`half i |> Maybe.andThen half |> Maybe.map f |> Maybe.withDefault 0` made a
`Just` at every stage for the next stage to take apart, through a call of the
library for each. Each of those functions (and
`Result.mapError`, `Maybe.map2`, `Tuple.mapBoth` and their like) is now written
as the `case` it is; a `case` whose subject is another `case` moves into that
one's branches, where what it asks about is there to see; and a small function
that makes what it gives (`half`, a validator that gives `Ok` or `Err`, a
function that gives a pair) is written out where a `case` takes its result
apart. What is left of the chain is its tests and its arithmetic, and nothing
is allocated: `Maybe/Result` went from 41.3 ms to 7.5 on wasm-gc and from
27.8 ms to 3.5 in native code. An argument is still worked out when Elm would
work it out, a crash included, and a branch is only written twice where it is
small. On wasm-gc, `List.any` and `List.all` with the function written at the
call are a loop there, as `map`, `filter` and the folds were: `list search`
went from 15.4 ms to 5.3.

On JavaScript the same is done to the program as the checker leaves it, a
module at a time, and `Maybe/Result` went from 15.6 ms to 2.1, the quickest of
the three. A bundle is sent to whoever runs it, so less is written out there:
a small function only inside its own module, and a call like `Maybe.map f m`
whose result nothing takes apart stays a call. exosphere's bundle is 0.1%
larger for it.

Three things under it did as much, and for every program. A `case` or a `let`
in the middle of an expression was a function made and called on the spot. It
is now statements in front of the statement it is in, or, where it is a small
question about a value, an expression: `m.$ === 'Just' ? m.a : 0`. A `case`
that names every constructor tested the last of them and ended in a `throw`
that nothing reached; the last constructor is now what is left, and a question
with two answers is an `if`. That took `interpreter` from 1.75 ms to 0.96 and,
with the statements, `list cons + match` from 19.9 to 13.6, and exosphere's
bundle from 2546 KB to 2352. And `modBy` by a number written at the call is a
remainder and a test, with no call, or the remainder alone where the question
is whether it is zero (`list fold` from 8.2 ms to 7.6).

`update loop` went the other way on JavaScript, from 15.3 ms to 18.0, and
nothing in it does more than it did. Its loop is at the limit of what V8 will
inline into one function, and a change to any one of its four functions moves
it across: given more room (`--max-inlined-bytecode-size-cumulative=4000`) the
program of before and of now both take 9.8 ms, and with no inlining both
take 23.

Native code still trails alm's own JavaScript by a little on `Dict` and
`list recursion`.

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

`tests/browser/wasmgc/run.py` does the same for wasm-gc, which has no elm to
be compared with, so alm's JavaScript is what it must agree with. An elm-ui
program (inputs, a slider, radio buttons, keyed and lazy rows, a table, SVG, a
plain-Html form with controlled inputs, key and mouse decoders) is compiled to
both, each page is put through the same 55 steps, and after every step all of
the page is written down: each element with its attributes, what its form
controls show, and where the browser laid it out. The 56 records are the
same. The two programs above then run on wasm-gc under their own harnesses,
and pass 37/37 and 12/12.

A wasm-gc program reaches the page through `tests/browser/wasmgc/host.js`
(`AlmWasm.start(bytes, { node, flags, ports })`); `alm make --target=wasm-gc`
writes the module only. Flags are decoded on both back ends by the decoder
elm makes for the type `main` gives them, so a `Maybe` is a `null` on the
page and a `List` an array, and flags of another shape stop the program with
elm's words for it (`Problem with the flags given to your Elm program on
initialization.`). Exosphere starts on wasm-gc and shows the page its
JavaScript build shows. Not there yet on wasm-gc: an incoming port's value
decoded by its type (a `String` or a `Json.Decode.Value` arrives as it
should, an `Int` or a record does not), HTTP beyond a `GET` of a URL, and
`Browser.Navigation.back`, `forward` and `reload`.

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
