// Compute-benchmark harness. For each workload:
//   * elm (official) — drive the workload's `bench` through a Platform.worker
//                      port; elm runs the compute synchronously inside `send`,
//                      so timing `send` measures compute (result dispatch is
//                      deferred and only used for the correctness check)
//   * alm (JS)      — call the exported `bench(size)` in-process, JIT-warmed
//   * alm (wasm-gc) — call `main_int()` on the instantiated module, warmed
//   * alm (native)  — spawn the AOT binary (min wall-time), then subtract the
//                     measured startup floor (a no-work binary) so the figure
//                     is COMPUTE only, matching how JS/wasm are timed (warm,
//                     in-process, no process startup).
// All four run the SAME Main.elm. Correctness is checked (all agree) before
// timing. Timing = median of TIMED runs after WARMUP runs.
//
// Every figure but native's comes from a node process of its own: one
// workload, one of elm / alm-js / wasm-gc. The elm harness is one bundle
// holding every workload, so in one process they share its kernel functions:
// after `fib` and the others had been through `A2` and `List.map`, those call
// sites had seen many shapes of function and elm's `list map 1M` measured
// 103 ms, against 25 ms run first. alm's bundles are one per workload and
// never paid that, which flattered alm by up to four times. And whichever of
// the three ran second in a process inherited the first one's heap.
//
// That heap matters, so each process starts by giving itself one that has
// held something large (`primeHeap`), as a program that has been running for
// a while has. In a process that has allocated nothing yet, V8 collects far
// more eagerly: elm's `list map 1M` takes 103 ms there and 26 ms after two
// million small objects have come and gone. The fresh figure is the one that
// flatters alm, so it is not the one reported.
import fs from "node:fs";
import { execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { createRequire } from "node:module";
import path from "node:path";

const require = createRequire(import.meta.url);
const dir = path.dirname(fileURLToPath(import.meta.url));
const build = path.join(dir, "build");

const WORKLOADS = [
  { name: "fib 35",              module: "Fib",          size: 35 },
  { name: "binary-trees d14×60", module: "BinaryTrees",  size: 60 },
  { name: "list map 1M",         module: "ListMap",      size: 1000000 },
  { name: "list filter 1M",      module: "ListFilter",   size: 1000000 },
  { name: "list fold 1M",        module: "ListFold",     size: 1000000 },
  { name: "Dict 100k build+get", module: "DictOps",      size: 100000 },
  { name: "mandelbrot 400²",     module: "Mandelbrot",   size: 400 },
  { name: "sort 100k ints",      module: "Sort",         size: 100000 },
  { name: "float-list sum 1M",   module: "FloatSum",     size: 1000000 },
  // List, as programs use it rather than as a pipeline of three kernels.
  { name: "list cons + match 500k",   module: "ListCons",      size: 500000 },
  { name: "list recursion 1k×500",    module: "ListRecursive", size: 500 },
  { name: "list append 300k",         module: "ListAppend",    size: 300000 },
  { name: "list of records 300k",     module: "ListRecords",   size: 300000 },
  { name: "list of strings 200k",     module: "ListStrings",   size: 200000 },
  { name: "list foldr cons 500k",     module: "ListFoldr",     size: 500000 },
  { name: "list zip/unzip 300k",      module: "ListZip",       size: 300000 },
  { name: "list sortBy 100k",         module: "ListSortBy",    size: 100000 },
  { name: "list search 1k×2000",      module: "ListSearch",    size: 2000 },
  { name: "list take/drop 300k",      module: "ListChunks",    size: 300000 },
  { name: "list named fns 500k",      module: "ListFunctions", size: 500000 },
  { name: "list filterMap 500k",      module: "ListMaybe",     size: 500000 },
  { name: "list of lists 500k",       module: "ListNested",    size: 500000 },
  // The rest of the language: what a program does when it is not in a list.
  { name: "strings 50k",            module: "Strings",       size: 50000 },
  { name: "string scanner 20k",     module: "StringChars",   size: 20000 },
  { name: "Dict String 100k",       module: "DictStrings",   size: 100000 },
  { name: "Set 50k",                module: "Sets",          size: 50000 },
  { name: "Array 200k",             module: "Arrays",        size: 200000 },
  { name: "interpreter d12×300",    module: "Interpreter",   size: 300 },
  { name: "records 5k×200",         module: "Records",       size: 5000 },
  { name: "closures 300k",          module: "Closures",      size: 300000 },
  { name: "Maybe/Result 500k",      module: "MaybeResult",   size: 500000 },
  { name: "update loop 200k",       module: "Update",        size: 200000 },
  { name: "Json 20k",               module: "JsonCodec",     size: 20000 },
  { name: "queens 9",               module: "Queens",        size: 9 },
];

// `node run.mjs <text>` runs the workloads whose module name contains the
// text, and leaves results.json as it is: a part of the table is not a result.
// `node run.mjs --one <module> <elm|js|wasm>` is the child that times one
// workload one way and prints the figure and the workload's result as JSON.
const child = process.argv[2] === "--one" ? process.argv[3] : null;
const engine = process.argv[4];
const only = child ? null : process.argv[2];
const selected = child
  ? WORKLOADS.filter((w) => w.module === child)
  : only ? WORKLOADS.filter((w) => w.module.includes(only)) : WORKLOADS;

const NATIVE_RUNS = 12;
const WARMUP = 10;
const TIMED = 25;

// The host functions a program without a DOM can reach: Math.*, and a float
// written to or read from text (String.fromFloat, Json), which goes through
// the module's memory.
let wasmMemory = null;
const host = {
  host_now: () => 0,
  host_ftoa: (x, out) => {
    const text = Buffer.from(String(x));
    new Uint8Array(wasmMemory.buffer, out, text.length).set(text);
    return text.length;
  },
  host_atof: (at, length, out) => {
    const text = Buffer.from(new Uint8Array(wasmMemory.buffer, at, length)).toString();
    if (text.length === 0 || /[\sxbo]/.test(text)) return 0;
    const number = +text;
    if (number !== number) return 0;
    new DataView(wasmMemory.buffer).setFloat64(out, number, true);
    return 1;
  },
};
const env = new Proxy({}, {
  get: (_, n) => {
    const s = String(n);
    if (s.startsWith("math_")) return Math[s.slice(5)] || (() => 0);
    return host[s] || (() => 0);
  },
});

function median(xs) {
  const s = [...xs].sort((a, b) => a - b);
  const m = s.length >> 1;
  return s.length % 2 ? s[m] : (s[m - 1] + s[m]) / 2;
}

async function loadWasm(file) {
  const { instance } = await WebAssembly.instantiate(fs.readFileSync(file), { env });
  wasmMemory = instance.exports.memory;
  return instance.exports.main_int;
}

function timeCalls(fn, warmup, timed) {
  let sink = 0;
  for (let i = 0; i < warmup; i++) sink += Number(fn());
  const ts = [];
  for (let i = 0; i < timed; i++) {
    const t = process.hrtime.bigint();
    sink += Number(fn());
    ts.push(Number(process.hrtime.bigint() - t) / 1e6);
  }
  if (sink === -1) console.log("");
  return median(ts);
}

// A native binary's first run is under a memory cap and a deadline
// (caprun.py): a miscompiled one can allocate without bound, and has taken the
// machine down before. Only a binary that came through that is run bare, for
// the timing.
function timeNative(bin, runs) {
  let best = Infinity, out = null;
  execFileSync("python3", ["-I", path.join(dir, "caprun.py"), bin], { stdio: ["ignore", "pipe", "inherit"] });
  for (let i = 0; i < runs; i++) {
    const once = timeOnce(bin);
    out = once.out;
    best = Math.min(best, once.ms);
  }
  return { ms: best, out };
}

function timeOnce(bin) {
  const t = process.hrtime.bigint();
  const out = execFileSync(bin, { timeout: 20000 }).toString().trim();
  return { ms: Number(process.hrtime.bigint() - t) / 1e6, out };
}

// Official-elm harness: a Platform.worker; `send` computes synchronously (see
// timeElm), the outgoing port updates elmLast on a later tick (used only to
// verify the result).
let elmLast = null;
function timeElm(elmApp, name, size, warmup, timed) {
  const send = () => elmApp.ports.toBench.send({ name, size });
  for (let i = 0; i < warmup; i++) send();
  const ts = [];
  for (let i = 0; i < timed; i++) {
    const t = process.hrtime.bigint();
    send();
    ts.push(Number(process.hrtime.bigint() - t) / 1e6);
  }
  return median(ts);
}

function primeHeap() {
  let held = [];
  for (let i = 0; i < 2e6; i++) held.push({ i });
  held = null;
}

if (child) {
  const w = selected[0];
  let ms, value;
  primeHeap();
  if (engine === "elm") {
    const elmApp = require(path.join(build, "ElmBench.js")).Elm.ElmBench.init();
    elmApp.ports.fromBench.subscribe((v) => { elmLast = v; });
    // the result arrives on a later tick — drain, then read it
    elmApp.ports.toBench.send({ name: w.module, size: w.size });
    await new Promise((r) => setTimeout(r, 0));
    value = BigInt(elmLast);
    ms = timeElm(elmApp, w.module, w.size, WARMUP, TIMED);
  } else if (engine === "js") {
    // The bundle publishes itself as `Elm`, the same shape official elm emits.
    const js = require(path.join(build, w.module + ".js")).Elm[w.module];
    const jsBench = () => js.bench(w.size);
    value = BigInt(jsBench());
    ms = timeCalls(jsBench, WARMUP, TIMED);
  } else {
    const wasmMain = await loadWasm(path.join(build, w.module + ".wasm"));
    value = BigInt(wasmMain());
    ms = timeCalls(wasmMain, WARMUP, TIMED);
  }
  console.log(JSON.stringify({ ms, value: String(value) }));
  process.exit(0);
}

// Startup floor: wall-time of a no-work native binary (dyld + GC init +
// worker-thread spawn). Subtracted from each workload so the reported figure
// is compute only, comparable to the warm in-process JS and wasm numbers.
//
// A program of a few milliseconds is mostly that start-up, which is not the
// same from one minute to the next: twelve runs of it against a floor taken
// minutes earlier gave `queens 9` as 0.8 ms one day and 1.7 the next, the
// program unchanged. Such a program is run `SHORT_RUNS` more times, turn
// about with the no-work binary, and the floor that is taken off every
// program is the least the no-work binary ever took.
const noop = path.join(build, "Noop.native");
let startupFloor = timeNative(noop, NATIVE_RUNS).ms;
const SHORT_MS = 10, SHORT_RUNS = 40;

const results = [];
for (const w of selected) {
  const timed = (how) => JSON.parse(execFileSync(
    process.execPath, [fileURLToPath(import.meta.url), "--one", w.module, how],
    { stdio: ["ignore", "pipe", "inherit"], timeout: 120000 },
  ).toString());
  const [elm, js, wasm] = [timed("elm"), timed("js"), timed("wasm")];
  const bin = path.join(build, w.module + ".native");
  const native = timeNative(bin, NATIVE_RUNS);
  if (native.ms - startupFloor < SHORT_MS) {
    for (let i = 0; i < SHORT_RUNS; i++) {
      startupFloor = Math.min(startupFloor, timeOnce(noop).ms);
      native.ms = Math.min(native.ms, timeOnce(bin).ms);
    }
  }
  if (js.value !== wasm.value || js.value !== native.out || js.value !== elm.value) {
    console.error(
      `DISAGREE ${w.name}: elm=${elm.value} js=${js.value} wasm=${wasm.value} native=${native.out}`);
    process.exit(1);
  }
  results.push({ name: w.name, elm: elm.ms, js: js.ms, wasm: wasm.ms, native: native.ms });
}
// Report native COMPUTE only: take off the fixed process-startup cost the
// warm in-process figures never pay.
for (const r of results) r.native = Math.max(0, r.native - startupFloor);

const pad = (s, n) => String(s).padEnd(n);
const num = (x) => x.toFixed(2).padStart(9);
const col = (s) => String(s).padStart(9);
console.log(
  "\n" + pad("workload", 26) + col("elm") + col("alm-js") + col("wasm-gc") +
  col("native") + "   alm-js vs elm   wasm vs elm"
);
console.log("-".repeat(100));
for (const r of results) {
  console.log(
    pad(r.name, 26) + num(r.elm) + num(r.js) + num(r.wasm) + num(r.native) +
    `   ${(r.elm / r.js).toFixed(2)}x`.padStart(15) +
    `   ${(r.elm / r.wasm).toFixed(2)}x`.padStart(14)
  );
}
if (!only) fs.writeFileSync(path.join(dir, "results.json"), JSON.stringify(results, null, 2));
console.log(
  "\n" + (only ? "results.json left alone" : "wrote results.json") + "  (ms, lower is better; median of " + TIMED +
  " timed calls after " + WARMUP + " warmup; native = min of " + NATIVE_RUNS +
  " runs, " + (NATIVE_RUNS + SHORT_RUNS) + " where under " + SHORT_MS + " ms, minus a " +
  startupFloor.toFixed(2) + " ms startup floor)"
);
