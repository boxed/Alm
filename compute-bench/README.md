# Compute benchmarks

Pure-computation micro-benchmarks for the alm backends — no DOM, no I/O — to
measure raw compute where the js-framework-benchmark (DOM-bound) can't. Each
`src/*.elm` is a value program (`main : Int`) exposing `bench : Int -> Int`, so
the *same* source runs on every backend and results are checked to agree.

Compared:

- **elm** — the official compiler with `--optimize`; the workloads are driven
  through a `Platform.worker` port, which runs the computation inside `send`.
- **alm (JS)** — `--target=js`, `bench(size)` called in-process.
- **alm (wasm-gc)** — `--target=wasm-gc`, `main_int()` on the instantiated module.
- **alm (native)** — `--target=native`, the binary run as a process, with the
  time of a program that does nothing taken off.

## Run

```sh
./build.sh              # compile every workload with elm and to js / wasm-gc / native
node run.mjs            # check the four agree, then time; writes results.json
node run.mjs ListSort   # only the workloads whose module name contains the text
```

Timing is the median of 25 timed calls after 10 warmup calls (native: the
fastest of 12 runs). Lower is better.

Every figure but native's comes from a node process of its own, for one
workload on one of elm / alm-js / wasm-gc, because what ran earlier in a process
changes the answer by more than the differences being measured:

- The elm harness is one bundle holding every workload. In one process they
  share its kernel functions, and after `fib` and the rest have been through
  `A2` and `List.map`, elm's list workloads run several times slower. alm's
  bundles are one per workload and never paid that.
- A process that has allocated nothing yet collects far more eagerly: elm's
  `list map 1M` takes 103 ms there and 26 to 33 ms once a couple of million
  objects have come and gone. Each process therefore starts by doing exactly
  that (`primeHeap`), which is the state a running program is in, and the
  one that does not flatter alm.

A native binary's first run is under a memory cap and a deadline (`caprun.py`).

## A native baseline

```sh
./baseline.py           # mandelbrot 400² in Rust (rustc -O) beside alm's native code
./baseline.py 2000      # another size; alm's is compiled for it under build/
```

`baseline/mandelbrot.rs` is `src/Mandelbrot.elm` in Rust, the same expressions
on `i64` and `f64`, timed as alm's native binary is: the whole process, the
fastest of a number of runs taken turn about, less a process that does nothing.
It is there twice, as the Elm is written and with the new `zi` worked out
before the new `zr`, because the two differ by a quarter (6.4 ms and 5.2 at
400², 158 and 127 at 2000²; alm's native code 5.2 and 127): in the first order
the compiler copies a register inside the loop, on the path each turn waits for
the last on.

## Workloads

| file | stresses |
|------|----------|
| `Fib` | naive recursion — call overhead + integer arithmetic, no allocation |
| `BinaryTrees` | allocation/GC churn — build & walk many short-lived trees |
| `ListMap`, `ListFilter`, `ListFold` | one kernel each over a million Ints |
| `DictOps` | balanced-tree build + lookup + fold |
| `Mandelbrot` | float math, no allocation |
| `Sort` | `List.sort` of a pseudo-random list + checksum |
| `FloatSum` | a million Floats mapped and folded |
| `ListCons` | a list built by `::` and taken apart by pattern matching |
| `ListRecursive` | the textbook non-tail-recursive `map`, `filter` and `sum` |
| `ListAppend` | `++`, `concat` and `concatMap` |
| `ListRecords`, `ListStrings` | lists of records and of strings through a pipeline |
| `ListFoldr` | `foldr` building a list |
| `ListZip` | `map2`, `unzip`, `indexedMap` |
| `ListSortBy` | `sortBy` on a record field, `sortWith` on a comparison, random order |
| `ListSearch` | `member`, `any`, `all`, `maximum` on short lists, many times |
| `ListChunks` | `take`, `drop`, `reverse`, `length` in a loop |
| `ListFunctions` | a pipeline of named, partially applied functions |
| `ListMaybe` | `filterMap` and `partition` |
| `ListNested` | lists of lists: `map` inside `map`, `concat` |
| `Strings` | `String` kernels: `split`, `join`, `replace`, `contains`, `toUpper`, `fromInt`, `++` |
| `StringChars` | a string taken apart a character at a time: `String.uncons`, folds over characters, `toList` and back |
| `DictStrings` | a `Dict String Int` as a word count: `update`, `get`, `foldl`, `filter`, `union` |
| `Sets` | `Set Int`: `insert`, `member`, `union`, `intersect`, `diff`, `foldl` |
| `Arrays` | `Array`: `push`, `get`, `set`, `map`, `foldl`, `slice` |
| `Interpreter` | a custom type walked by `case`: an expression tree built, simplified and evaluated |
| `Records` | records read and updated field by field, nested |
| `Closures` | functions as values: partial application, composition, a list of closures |
| `MaybeResult` | chains of `Maybe` and `Result` (`map`, `andThen`, `withDefault`) and tuples |
| `Update` | the shape of an application: a `Msg` type, a model record, `update` in a loop |
| `JsonCodec` | `Json.Encode` to a string and `Json.Decode` back into records |
| `Queens` | backtracking search: recursion, a board kept as a list of columns, integer tests |

Note: Elm's `Int` is JS `f64` (exact to 2^53) on the JS backend but `i64` on the
wasm/native backends — workloads keep intermediate values under 2^53 so all three
agree. The correctness check fails loudly if a workload overflows that.
