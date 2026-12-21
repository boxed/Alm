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
];

// `node run.mjs <text>` runs the workloads whose module name contains the
// text, and leaves results.json as it is: a part of the table is not a result.
const only = process.argv[2];
const selected = only ? WORKLOADS.filter((w) => w.module.includes(only)) : WORKLOADS;

const NATIVE_RUNS = 12;
const WARMUP = 10;
const TIMED = 25;

// Stub the env imports (pure compute touches none except Math.*).
const env = new Proxy({}, {
  get: (_, n) => {
    const s = String(n);
    if (s.startsWith("math_")) return Math[s.slice(5)] || (() => 0);
    return () => 0;
  },
});

function median(xs) {
  const s = [...xs].sort((a, b) => a - b);
  const m = s.length >> 1;
  return s.length % 2 ? s[m] : (s[m - 1] + s[m]) / 2;
}

async function loadWasm(file) {
  const { instance } = await WebAssembly.instantiate(fs.readFileSync(file), { env });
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
    const t = process.hrtime.bigint();
    out = execFileSync(bin, { timeout: 20000 }).toString().trim();
    best = Math.min(best, Number(process.hrtime.bigint() - t) / 1e6);
  }
  return { ms: best, out };
}

// Official-elm harness: one long-lived Platform.worker; `send` computes
// synchronously (see timeElm), the outgoing port updates elmLast on a later
// tick (used only to verify the result).
const elmApp = require(path.join(build, "ElmBench.js")).Elm.ElmBench.init();
let elmLast = null;
elmApp.ports.fromBench.subscribe((v) => { elmLast = v; });

function timeElm(name, size, warmup, timed) {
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

// Startup floor: wall-time of a no-work native binary (dyld + GC init +
// worker-thread spawn). Subtracted from each workload so the reported figure
// is compute only, comparable to the warm in-process JS and wasm numbers.
const startupFloor = timeNative(path.join(build, "Noop.native"), NATIVE_RUNS).ms;

const results = [];
for (const w of selected) {
  // The bundle publishes itself as `Elm`, the same shape official elm emits.
  const js = require(path.join(build, w.module + ".js")).Elm[w.module];
  const jsBench = () => js.bench(w.size);
  const wasmMain = await loadWasm(path.join(build, w.module + ".wasm"));
  const nativeBin = path.join(build, w.module + ".native");
  // correctness (elm result arrives on a later tick — drain, then compare)
  const jsVal = BigInt(jsBench());
  const wasmVal = BigInt(wasmMain());
  const native = timeNative(nativeBin, NATIVE_RUNS);
  const natVal = BigInt(native.out);
  elmApp.ports.toBench.send({ name: w.module, size: w.size });
  await new Promise((r) => setTimeout(r, 0));
  const elmVal = BigInt(elmLast);
  if (jsVal !== wasmVal || jsVal !== natVal || jsVal !== elmVal) {
    console.error(
      `DISAGREE ${w.name}: elm=${elmVal} js=${jsVal} wasm=${wasmVal} native=${natVal}`);
    process.exit(1);
  }

  const elmMs = timeElm(w.module, w.size, WARMUP, TIMED);
  const jsMs = timeCalls(jsBench, WARMUP, TIMED);
  const wasmMs = timeCalls(wasmMain, WARMUP, TIMED);
  // Report native COMPUTE only: take off the fixed process-startup cost the
  // warm in-process figures never pay.
  const nativeMs = Math.max(0, native.ms - startupFloor);
  results.push({ name: w.name, elm: elmMs, js: jsMs, wasm: wasmMs, native: nativeMs });
}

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
  " runs minus a " + startupFloor.toFixed(2) + " ms startup floor)"
);
