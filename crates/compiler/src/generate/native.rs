//! Native backend: compile the lowered IR to a binary via LLVM (inkwell).
//!
//! The codegen builds an LLVM module directly through inkwell's typed
//! builder, verifies it, and emits an object file with the host target
//! machine. The object is linked against the runtime (`native_runtime.c`
//! for now) into an executable.
//!
//! Representation matches the JS backend's conventions: every value is an
//! opaque boxed pointer (`ptr`), numbers and comparisons are runtime
//! calls, `if`/`case` compile to basic blocks, and tail-recursive
//! functions compile to a loop over stack slots. Memory is not yet
//! reclaimed — reference counting is a later pass.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use inkwell::builder::Builder;
use inkwell::context::Context;
use inkwell::attributes::AttributeLoc;
use inkwell::module::{Linkage, Module};
use inkwell::targets::{
    CodeModel, FileType, InitializationConfig, RelocMode, Target as LlvmTarget, TargetMachine,
};
use inkwell::types::{FloatType, IntType, PointerType};
use inkwell::values::{
    BasicMetadataValueEnum, FloatValue, FunctionValue, GlobalValue, IntValue, PointerValue,
};
use inkwell::{AddressSpace, FloatPredicate, IntPredicate, OptimizationLevel};

use crate::ir::{Branch, Expr, Function, PrimOp, Program, Step, Test};

/// The native runtime, compiled from Rust to a static library by
/// `build.rs`. Linked into every native binary — the Rust twin of the JS
/// backend's embedded `runtime.js`.
pub const RUNTIME_LIB: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/libalm_runtime.a"));

/// The regex engine glue (`fancy-regex` behind a C ABI), as a single
/// relocatable object with everything but the `alm_rx_*` entry points
/// localized, so its private `std` doesn't clash with the runtime's at link.
pub const REGEX_OBJ: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/libalm_regex.o"));

/// What a program that mentions no regex is linked with in place of
/// `REGEX_OBJ` (`regex_none.c`).
pub const REGEX_NONE_OBJ: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/regex_none.o"));

/// The setjmp/longjmp shim for Bytes.Decode failure (C, for `returns_twice`
/// correctness); provides `alm_bytes_try` / `alm_bytes_fail`.
pub const BYTES_JMP_OBJ: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/bytes_jmp.o"));

/// Register-spill trampoline for the custom Immix-lite collector
/// (`immix_collect_roots`); the runtime's `immix_mark_and_sweep` does the work.
pub const IMMIX_GC_OBJ: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/immix_gc.o"));

/// The same runtime as optimized LLVM bitcode. Merged into each program
/// module (as `available_externally`) so LLVM can inline the runtime's hot
/// primitives into generated code; the real symbols still come from the
/// static library at link time.
pub const RUNTIME_BC: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/alm_runtime.bc"));

pub use super::OptLevel;

impl OptLevel {
    fn machine_level(self) -> OptimizationLevel {
        match self {
            OptLevel::Debug => OptimizationLevel::None,
            OptLevel::Release => OptimizationLevel::Default,
        }
    }
    /// The new-pass-manager pipeline string for `run_passes`.
    fn pass_pipeline(self) -> &'static str {
        match self {
            OptLevel::Debug => "default<O0>",
            OptLevel::Release => "default<O2>",
        }
    }
}

/// Compile `program` into a native executable at `output`.
pub fn build(program: &Program, output: &Path, opt: OptLevel) -> Result<(), String> {
    build_keeping(program, output, opt, None)
}

/// `build`, with a directory that outlives the build: for the files every
/// program is linked with (see `link_inputs`), and for the objects of the
/// program itself, each kept for as long as the code it was compiled from
/// stays as it is (see `emit_units`).
pub fn build_keeping(
    program: &Program,
    output: &Path,
    opt: OptLevel,
    kept: Option<&Path>,
) -> Result<(), String> {
    let mut stages = Stages::start();
    LlvmTarget::initialize_native(&InitializationConfig::default())?;

    let build_dir = output.with_extension("build");
    std::fs::create_dir_all(&build_dir)
        .map_err(|e| format!("could not create {}: {}", build_dir.display(), e))?;
    // The build dir only holds transient link inputs (runtime archive, regex
    // object, program objects) — the final binary is written straight to
    // `output`. Remove it when the build ends, on success or error, so
    // repeated builds don't accumulate ~7MB apiece. ALM_DUMP_IR keeps it so the
    // dumped `program.ll` (and the rest) survive for inspection.
    let dumps = std::env::var_os("ALM_DUMP_IR").is_some() || std::env::var_os("ALM_DUMP_IR_PRE").is_some();
    let _cleanup = BuildDirGuard { dir: build_dir.clone(), keep: dumps };

    // With the runtime's bitcode merged in (`ALM_MERGE_RUNTIME`) there is
    // one module, the program and the runtime, and it stays whole.
    let merge_runtime = std::env::var("ALM_MERGE_RUNTIME").is_ok();
    let plan = Plan::of(program, merge_runtime);
    stages.done("plan");
    let objects = if !plan.units.is_empty() {
        // A build that is asked what it generated generates it.
        let objects = if dumps { None } else { kept.and_then(|kept| Kept::at(kept, opt)) };
        let emitted = emit_units(program, &plan, opt, &build_dir, objects.as_ref(), &mut stages)?;
        if let Some(objects) = &objects {
            objects.tidy(&emitted);
            stages.done("tidy");
        }
        emitted
    } else {
        let context = Context::create();
        let mut cg = Codegen::new(&context, false);
        cg.emit_program(program, &plan);
        stages.done("emit");
        cg.module
            .verify()
            .map_err(|e| format!("internal error: generated invalid LLVM IR:\n{}", e))?;
        stages.done("verify");
        vec![emit_whole(&cg.module, &context, opt, merge_runtime, &build_dir, &mut stages)?]
    };
    link(&objects, uses_regex(program), &build_dir, output, kept, &mut stages)
}

/// Whether a program can come to the regex engine: only through the kernel
/// of elm/regex, which it would have to name. (A program that does not is
/// linked without the engine: `REGEX`.)
fn uses_regex(program: &Program) -> bool {
    fn names(expr: &Expr) -> bool {
        let named = match expr {
            Expr::Foreign { module, .. } => module.as_str().contains("Regex"),
            Expr::CallBuiltin { symbol, .. } => symbol.contains("Regex"),
            _ => false,
        };
        named || expr.children().into_iter().any(names)
    }
    program.functions.iter().any(|function| names(&function.body))
        || program.values.iter().any(|value| names(&value.body))
}

/// `ALM_TIMING`: how long each stage of a native build took. Nearly all of a
/// native build is spent here rather than in the front end, so the one
/// `generate` figure the front end's table has for it says very little.
pub(crate) struct Stages {
    since: std::time::Instant,
    took: Vec<(&'static str, f64)>,
    /// What a stage has to say about itself besides how long it took.
    notes: Vec<String>,
}

impl Stages {
    pub(crate) fn start() -> Stages {
        Stages { since: std::time::Instant::now(), took: Vec::new(), notes: Vec::new() }
    }

    /// The stage that just ended.
    fn done(&mut self, stage: &'static str) {
        let now = std::time::Instant::now();
        self.took.push((stage, (now - self.since).as_secs_f64() * 1e3));
        self.since = now;
    }
}

impl Drop for Stages {
    fn drop(&mut self) {
        if crate::project::timing::enabled() && !self.took.is_empty() {
            let stages: Vec<String> =
                self.took.iter().map(|(stage, ms)| format!("{stage} {ms:.1} ms")).collect();
            eprintln!("── alm native ── {}", stages.join(", "));
            for note in &self.notes {
                eprintln!("  {note}");
            }
        }
    }
}

/// A program that is one module, as one object: the runtime's bitcode
/// merged in for cross-module inlining if that was asked for, the optimizer,
/// and the object written. Where the object is.
fn emit_whole<'ctx>(
    module: &Module<'ctx>,
    context: &'ctx Context,
    opt: OptLevel,
    merge_runtime: bool,
    build_dir: &Path,
    stages: &mut Stages,
) -> Result<PathBuf, String> {
    let (triple, machine) = host_machine(opt)?;
    module.set_triple(&triple);
    module
        .set_data_layout(&machine.get_target_data().get_data_layout());
    stages.done("target");

    // The pure generated IR, before the runtime is merged in and before LLVM
    // optimizes — so it shows exactly what the typed backend emitted, with no
    // inlining or UB-exploitation (dead-code elimination, GVN) applied. This is
    // the form to read when a value is corrupted or a call vanishes post-O2:
    // ALM_DUMP_IR shows the optimized result, ALM_DUMP_IR_PRE the source of it.
    if std::env::var_os("ALM_DUMP_IR_PRE").is_some() {
        let _ = module.print_to_file(build_dir.join("program.pre.ll"));
    }

    // Merge the runtime bitcode so the optimizer can inline the runtime's
    // hot primitives (rt_add, rt_ctor, rt_apply, the list kernels …) into
    // generated code. Every definition it brings in is marked
    // `available_externally`: available for inlining but not emitted, so the
    // real symbols still resolve to the static library at link time (and no
    // symbol is duplicated).
    // The runtime-bitcode merge is DISABLED by default: re-optimizing the
    // runtime's GC-walking internals together with generated code produced
    // frames where a live object's last reference was invisible to the
    // conservative collector's root scan — nondeterministic use-after-
    // reclaim (elm-tries' amplified reproducer: 9/10 crashes merged, 0/10
    // unmerged; the same class behind the elm-safe-recursion crashes).
    // Every rt_* call now crosses a real C-ABI boundary into the static
    // library, whose rustc-compiled code keeps roots spilled around calls.
    // ALM_MERGE_RUNTIME=1 re-enables the merge for perf experiments; making
    // it safe needs selective inlining (leaf-only primitives) or precise
    // root spilling first.
    // ALM_MERGE_RUNTIME=1 re-enables the merge for perf experiments; the parse
    // and relinkage below are only needed for it, so the default (unmerged)
    // build skips them entirely.
    if merge_runtime {
        let buffer = inkwell::memory_buffer::MemoryBuffer::create_from_memory_range_copy(
            RUNTIME_BC,
            "alm_runtime",
        );
        let runtime_module = Module::parse_bitcode_from_buffer(&buffer, context)
            .map_err(|e| format!("could not parse runtime bitcode: {}", e))?;
        // The typed backend emits DWARF debug info (line tables mapping
        // generated code back to `.elm` source) and sets the "Debug Info
        // Version"/"Dwarf Version" module flags. The runtime bitcode (from
        // rustc) may carry its own debug info and conflicting flag values, which
        // makes `link_in_module` fail. Strip the runtime's debug info so only
        // the program's survives; the program's line tables are preserved
        // through the link and O2.
        runtime_module.strip_debug_info();
        // Any externally-visible definition (External, but also the WeakODR /
        // LinkOnce linkages rustc gives small `#[no_mangle]` fns it wants to
        // inline) is also in the static library, so make it inline-only
        // (`available_externally`, resolved to the .a); otherwise it is emitted
        // in both program.o and runtime.a and the link fails with a duplicate
        // symbol. Only truly-internal helpers (value_eq, the allocator, …) stay
        // as merged definitions.
        let externally_visible = |l: Linkage| {
            !matches!(l, Linkage::Internal | Linkage::Private | Linkage::AvailableExternally)
        };
        for function in runtime_module.get_functions() {
            if function.count_basic_blocks() > 0 && externally_visible(function.get_linkage()) {
                function.set_linkage(Linkage::AvailableExternally);
            }
        }
        let mut global = runtime_module.get_first_global();
        while let Some(g) = global {
            global = g.get_next_global();
            if g.get_initializer().is_some() && externally_visible(g.get_linkage()) {
                g.set_linkage(Linkage::AvailableExternally);
            }
        }
        module
            .link_in_module(runtime_module)
            .map_err(|e| format!("could not merge runtime bitcode: {}", e))?;
    }

    // The merged module before optimization: generated code + the runtime's
    // (available_externally) definitions, but no inlining/DCE yet. Reading the
    // runtime primitive bodies here shows what O2 will inline and fold.
    if std::env::var_os("ALM_DUMP_IR_PRE").is_some() {
        let _ = module.print_to_file(build_dir.join("program.merged.ll"));
    }

    optimize(module, context, &machine, opt)?;
    stages.done("optimize");
    if std::env::var_os("ALM_DUMP_IR").is_some() {
        let _ = module.print_to_file(build_dir.join("program.ll"));
    }
    let object = build_dir.join("program.o");
    machine
        .write_to_file(module, FileType::Object, &object)
        .map_err(|e| e.to_string())?;
    stages.done("object");
    Ok(object)
}

/// The objects of a program and what every program is linked with
/// (`link_inputs`), made the executable at `output`.
///
/// What the program does not come to of what it is linked with is left out
/// (`-dead_strip`): of the runtime that is the parts of the standard library
/// nothing in it uses, a third of what the executable would be. The program's
/// own objects have nothing of the kind left (`Program::reached`). Only where
/// the linker is known to do this of itself, a function at a time, which is
/// on macOS; `ALM_NO_DEAD_STRIP` for all of it.
fn link(
    objects: &[PathBuf],
    regex: bool,
    build_dir: &Path,
    output: &Path,
    kept: Option<&Path>,
    stages: &mut Stages,
) -> Result<(), String> {
    // The C compiler driver is used purely as a linker — no C is compiled.
    let inputs = link_inputs(build_dir, kept)?;
    let mut args: Vec<&Path> = objects.iter().map(PathBuf::as_path).collect();
    // The regex engine, or what stands in for it.
    let without = if regex { REGEX_NONE } else { REGEX };
    args.extend(inputs.iter().map(PathBuf::as_path).filter(|input| !input.ends_with(without)));
    let flags: &[&str] = match cfg!(target_os = "macos") && std::env::var_os("ALM_NO_DEAD_STRIP").is_none() {
        true => &["-Wl,-dead_strip"],
        false => &[],
    };
    // macOS has all of these in libSystem, which `cc` always links. Elsewhere
    // they are separate libraries and the trigonometry in Basics (sin, atan2,
    // fma …) goes unresolved without them. Libraries come after the objects
    // that need them: GNU ld resolves in the order given.
    if cfg!(not(target_os = "macos")) {
        args.extend([Path::new("-lm"), Path::new("-lpthread"), Path::new("-ldl")]);
    }
    stages.done("write inputs");
    let linked = match kept.and_then(|kept| DirectLinker::known(kept, &args, output, flags)) {
        Some(direct) => direct.run().or_else(|_| {
            // Whatever went wrong, `cc` is who says what, and who is asked
            // again the next time.
            direct.forget();
            run_cc(&args, output, flags)
        }),
        None => run_cc(&args, output, flags),
    };
    stages.done("link");
    linked
}

fn run_cc(inputs: &[&Path], output: &Path, flags: &[&str]) -> Result<(), String> {
    let mut args = inputs.to_vec();
    args.extend([Path::new("-o"), output]);
    args.extend(flags.iter().map(Path::new));
    run_linker("cc", &args)
}

/// The linker, run as `cc` would run it but without `cc`.
///
/// `cc` links nothing itself: it works out where the linker and the system's
/// libraries are and runs the linker, and that takes it 12 ms of the 45 a
/// program takes to link, every time, to arrive at the same answer. So the
/// answer is kept with the rest of what a project keeps (`link_inputs`): `cc`
/// is asked what it would run (`-###`) and that is run from then on, for as
/// long as nothing it was worked out from has changed (`stamp`). Should the
/// linker fail run this way, `cc` is run as before, and asked again next
/// time.
///
/// Only where `cc` is known to answer in this form, which is on macOS; and
/// `ALM_LINK_WITH_CC` has `cc` run every time.
struct DirectLinker {
    file: PathBuf,
    command: Vec<std::ffi::OsString>,
}

impl DirectLinker {
    const INPUTS: &'static str = "@inputs";
    const OUTPUT: &'static str = "@output";

    fn known(kept: &Path, inputs: &[&Path], output: &Path, flags: &[&str]) -> Option<DirectLinker> {
        if !cfg!(target_os = "macos") || std::env::var_os("ALM_LINK_WITH_CC").is_some() {
            return None;
        }
        let file = kept.join(env!("ALM_LINK_INPUTS_ID")).join("linker");
        let template = DirectLinker::read(&file, flags).or_else(|| {
            let template = DirectLinker::ask(inputs, output, flags)?;
            let stamp = DirectLinker::stamp(&template[0], flags);
            // Whole or not at all: another build may be reading it.
            let written = file.with_extension(format!("{}.tmp", std::process::id()));
            std::fs::write(&written, format!("{stamp}\n{}\n", template.join("\n"))).ok()?;
            std::fs::rename(&written, &file).ok()?;
            Some(template)
        })?;
        let mut command: Vec<std::ffi::OsString> = Vec::with_capacity(template.len() + inputs.len());
        for arg in template {
            match arg.as_str() {
                DirectLinker::INPUTS => command.extend(inputs.iter().map(|input| input.as_os_str().to_owned())),
                DirectLinker::OUTPUT => command.push(output.as_os_str().to_owned()),
                _ => command.push(arg.into()),
            }
        }
        Some(DirectLinker { file, command })
    }

    /// What was kept, if it is still what `cc` would say.
    fn read(file: &Path, flags: &[&str]) -> Option<Vec<String>> {
        let text = std::fs::read_to_string(file).ok()?;
        let mut lines = text.lines();
        let stamp = lines.next()?;
        let template: Vec<String> = lines.map(str::to_string).collect();
        (template.len() > 2 && stamp == DirectLinker::stamp(&template[0], flags)).then_some(template)
    }

    /// Everything `cc` goes by, as far as can be told without running it:
    /// what it is asked for besides the inputs, which `cc` it is, which
    /// Xcode is selected, the variables that point it elsewhere, and the
    /// linker itself, which is replaced when the tools are.
    fn stamp(linker: &str, flags: &[&str]) -> String {
        let cc = std::env::var_os("PATH").and_then(|path| {
            std::env::split_paths(&path).map(|dir| dir.join("cc")).find(|cc| cc.is_file())
        });
        let variables: Vec<Option<std::ffi::OsString>> =
            ["DEVELOPER_DIR", "SDKROOT", "MACOSX_DEPLOYMENT_TARGET", "TOOLCHAINS"]
                .iter()
                .map(std::env::var_os)
                .collect();
        let selected = std::fs::read_link("/var/db/xcode_select_link").ok();
        let found = std::fs::metadata(linker).ok().map(|found| (found.len(), found.modified().ok()));
        format!("{flags:?} {cc:?} {selected:?} {variables:?} {found:?}").replace('\n', " ")
    }

    /// Ask `cc` what it would run to link these, and put `INPUTS` and
    /// `OUTPUT` where they are in it. None unless it is the linker, with
    /// the inputs side by side and in order.
    fn ask(inputs: &[&Path], output: &Path, flags: &[&str]) -> Option<Vec<String>> {
        let asked =
            Command::new("cc").arg("-###").args(inputs).arg("-o").arg(output).args(flags).output().ok()?;
        if !asked.status.success() {
            return None;
        }
        let said = String::from_utf8(asked.stderr).ok()?;
        let line = said.lines().rev().find(|line| line.trim_start().starts_with('"'))?;
        // Each argument is in double quotes, with a backslash before a
        // quote or a backslash in it.
        let mut args: Vec<String> = Vec::new();
        let mut chars = line.chars();
        while let Some(c) = chars.next() {
            if c != '"' {
                continue;
            }
            let mut arg = String::new();
            loop {
                match chars.next()? {
                    '"' => break,
                    '\\' => arg.push(chars.next()?),
                    c => arg.push(c),
                }
            }
            args.push(arg);
        }
        if Path::new(args.first()?).file_name()? != "ld" || args.iter().any(|arg| arg.contains('\n')) {
            return None;
        }
        let inputs: Vec<&str> = inputs.iter().map(|input| input.to_str()).collect::<Option<_>>()?;
        let first = args.iter().position(|arg| arg == inputs[0])?;
        if args.get(first..first + inputs.len())? != inputs {
            return None;
        }
        args.splice(first..first + inputs.len(), [DirectLinker::INPUTS.to_string()]);
        let at = args.iter().position(|arg| arg == "-o")? + 1;
        if args.get(at)? != output.to_str()? {
            return None;
        }
        args[at] = DirectLinker::OUTPUT.to_string();
        Some(args)
    }

    fn run(&self) -> Result<(), String> {
        let done = Command::new(&self.command[0])
            .args(&self.command[1..])
            .output()
            .map_err(|e| format!("could not run the linker: {e}"))?;
        match done.status.success() {
            true => Ok(()),
            false => Err(format!("linking failed:\n{}", String::from_utf8_lossy(&done.stderr))),
        }
    }

    fn forget(&self) {
        let _ = std::fs::remove_file(&self.file);
    }
}

/// The regex engine among `LINK_INPUTS`, and what stands in for it in a
/// program that mentions no regex (`uses_regex`): a program is linked with
/// one of the two.
const REGEX: &str = "regex.o";
const REGEX_NONE: &str = "regex_none.o";

/// What every native program is linked with, and the name each goes by:
/// - the runtime library;
/// - the regex glue object, which resolves the elm/regex kernels' engine, and
///   what a program without a regex has in its place;
/// - the setjmp/longjmp shim behind a failing `Bytes.Decode`;
/// - the custom Immix-lite GC's register-spill trampoline (the runtime does
///   the collection, and all allocation is its own immix heap — there is no
///   external allocator to link).
const LINK_INPUTS: [(&str, &[u8]); 5] = [
    ("runtime.a", RUNTIME_LIB),
    (REGEX, REGEX_OBJ),
    (REGEX_NONE, REGEX_NONE_OBJ),
    ("bytes_jmp.o", BYTES_JMP_OBJ),
    ("immix_gc.o", IMMIX_GC_OBJ),
];

/// Put the `LINK_INPUTS` where the linker can read them, and say where.
///
/// They are 23 MB that are the same for every program this compiler builds, so
/// given somewhere that outlives the build (`kept`: the project's cache) they
/// are written there once, under the number the build script gave their
/// contents — a compiler with another runtime looks under another number, and
/// clears away what an earlier one left. Without `kept`, or if anything about
/// it fails, they go in the build directory and are removed with it.
fn link_inputs(build_dir: &Path, kept: Option<&Path>) -> Result<Vec<PathBuf>, String> {
    if let Some(kept) = kept {
        if let Some(paths) = kept_link_inputs(kept) {
            return Ok(paths);
        }
    }
    LINK_INPUTS
        .iter()
        .map(|(name, bytes)| {
            let path = build_dir.join(name);
            std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
            Ok(path)
        })
        .collect()
}

fn kept_link_inputs(kept: &Path) -> Option<Vec<PathBuf>> {
    let id = env!("ALM_LINK_INPUTS_ID");
    let dir = kept.join(id);
    let paths: Vec<PathBuf> = LINK_INPUTS.iter().map(|(name, _)| dir.join(name)).collect();
    // A file is only ever moved into place whole (below), so one that is
    // there, under this number, with the right length, is the right file.
    let whole = |path: &PathBuf, bytes: &[u8]| {
        std::fs::metadata(path).is_ok_and(|found| found.len() == bytes.len() as u64)
    };
    if paths.iter().zip(&LINK_INPUTS).all(|(path, (_, bytes))| whole(path, bytes)) {
        return Some(paths);
    }
    std::fs::create_dir_all(&dir).ok()?;
    for (path, (name, bytes)) in paths.iter().zip(&LINK_INPUTS) {
        if whole(path, bytes) {
            continue;
        }
        // Written under a name of this process's own and then renamed: another
        // build of the same project may be doing the same thing right now.
        let temporary = dir.join(format!("{name}.{}.tmp", std::process::id()));
        if std::fs::write(&temporary, bytes).and_then(|()| std::fs::rename(&temporary, path)).is_err() {
            let _ = std::fs::remove_file(&temporary);
            return None;
        }
    }
    // What another compiler's runtime left here is of no use to this one.
    if let Ok(entries) = std::fs::read_dir(kept) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && entry.file_name() != std::ffi::OsStr::new(id) {
                let _ = std::fs::remove_dir_all(path);
            }
        }
    }
    Some(paths)
}

/// The machine this build is for: the one it is running on. Host cpu and
/// features, so that generated functions' target attributes match the runtime
/// bitcode's (built with target-cpu=native) and LLVM can inline one into the
/// other.
fn host_machine(opt: OptLevel) -> Result<(inkwell::targets::TargetTriple, TargetMachine), String> {
    let triple = TargetMachine::get_default_triple();
    let target = LlvmTarget::from_triple(&triple).map_err(|e| e.to_string())?;
    let cpu = TargetMachine::get_host_cpu_name();
    let features = TargetMachine::get_host_cpu_features();
    let machine = target
        .create_target_machine(
            &triple,
            cpu.to_str().unwrap(),
            features.to_str().unwrap(),
            opt.machine_level(),
            RelocMode::PIC,
            CodeModel::Default,
        )
        .ok_or("could not create target machine")?;
    Ok((triple, machine))
}

/// About how much of a program, by `weight`, goes in one object. A program
/// of less than two of these is one module.
///
/// It is small next to a program, and so there are many objects to one: that
/// is what an object kept from the last build is worth (`emit_units`), since
/// what a change has compiled again is the object it is in, at some 70
/// microseconds to a unit of weight with the optimizer on. A build from
/// nothing pays for it with what each object costs to set up: elm-geometry,
/// 58,000 in weight, took 417 ms in objects of 1,500, 428 ms in objects of
/// 750 and 447 ms in objects of 400, and its largest object 172, 86 and
/// 57 ms.
const UNIT_WEIGHT: usize = 750;

/// How much there is of an expression: the expressions it is made of, one
/// by one. It is what a program is shared out between objects by, so all it
/// has to say is which of two functions is the larger, roughly.
fn weight(expr: &Expr) -> usize {
    1 + expr.children().into_iter().map(weight).sum::<usize>()
}

/// Which of a function's parameters its second way in takes as doubles
/// (`Codegen::emit_function`), if it has one: it does arithmetic on a
/// parameter that is a Float.
fn doubles_of(function: &Function) -> Option<Vec<bool>> {
    let doubles: Vec<bool> = function
        .params
        .iter()
        .enumerate()
        .map(|(i, name)| {
            i >= function.captures && function.floats.contains(name) && used_as_float(&function.body, name)
        })
        .collect();
    doubles.contains(&true).then_some(doubles)
}

/// One of the objects of a program: a run of its functions, and of the
/// functions that work out its top-level values.
struct Unit {
    /// The name of the first thing in it, which no other object has.
    name: String,
    functions: std::ops::Range<usize>,
    values: std::ops::Range<usize>,
    weight: usize,
}

/// Which object each part of a program goes in: every function, and the
/// function that works out each top-level value. The parts are taken in the
/// order the program has them, a run of them to each object.
///
/// It is decided here, before any code is generated, because each object is
/// generated by the thread that goes on to optimize and compile it
/// (`emit_units`): that thread has to know what is its own.
///
/// Where one run ends and the next begins is up to what is there, and not to
/// how much came before it: see `Plan::share`. So a change to one definition
/// moves the ends of its own object at most, and every other object is what
/// it was the last time: which is what lets them be kept. (Runs of equal
/// weight, which this used to make, all move when any one function grows.)
struct Plan<'a> {
    /// None of them for a program that is one module.
    units: Vec<Unit>,
    /// The `weight` of the whole program.
    weight: usize,
    /// `doubles_of` each of `Program::functions` (`ALM_NO_FLOAT_ENTRY`:
    /// none has any).
    doubles: Vec<Option<Vec<bool>>>,
    /// Where in `Program::functions` the function of a name is.
    index: HashMap<&'a str, usize>,
}

impl<'a> Plan<'a> {
    /// `whole`: the program is to be one object whatever its size.
    /// `ALM_NATIVE_UNITS=n` asks for about `n` objects (`1`: one module).
    fn of(program: &'a Program, whole: bool) -> Plan<'a> {
        let float_entry = std::env::var_os("ALM_NO_FLOAT_ENTRY").is_none();
        let doubles = program
            .functions
            .iter()
            .map(|function| if float_entry { doubles_of(function) } else { None })
            .collect();
        let index = program
            .functions
            .iter()
            .enumerate()
            .map(|(at, function)| (function.name.as_str(), at))
            .collect();
        let functions = program.functions.len();
        let weights: Vec<usize> = program
            .functions
            .iter()
            .map(|function| function.params.len() + weight(&function.body))
            .chain(program.values.iter().map(|value| weight(&value.body)))
            .collect();
        let total: usize = weights.iter().sum();
        let mut plan = Plan { units: Vec::new(), weight: total, doubles, index };
        let wanted = std::env::var("ALM_NATIVE_UNITS")
            .ok()
            .and_then(|text| text.parse::<usize>().ok())
            .filter(|&n| n > 0);
        let target = match wanted {
            Some(n) => (total / n).max(1),
            None => UNIT_WEIGHT,
        };
        if whole || wanted == Some(1) || total < 2 * target {
            return plan;
        }

        // The definitions, each with what was lifted out of it: a function's
        // lambdas and local functions come before it, and their names are its
        // name and more.
        let lifted_from = |name: &str, root: &str| {
            name.len() > root.len() && name.starts_with(root) && name.as_bytes()[root.len()] == b'$'
        };
        let mut groups: Vec<Group> = Vec::new();
        let mut end = functions;
        while end > 0 {
            let root = program.functions[end - 1].name.as_str();
            let mut start = end - 1;
            while start > 0 && lifted_from(&program.functions[start - 1].name, root) {
                start -= 1;
            }
            groups.push(Group::of(start..end, root, &weights));
            end = start;
        }
        groups.reverse();
        groups.extend(
            program
                .values
                .iter()
                .enumerate()
                .map(|(at, value)| Group::of(functions + at..functions + at + 1, &value.name, &weights)),
        );

        let mut runs = Vec::new();
        Plan::share(&groups, target, 0, &mut runs);
        if runs.len() < 2 {
            return plan;
        }
        for (items, weight) in runs {
            let name = match items.start < functions {
                true => program.functions[items.start].name.clone(),
                false => program.values[items.start - functions].name.clone(),
            };
            plan.units.push(Unit {
                name,
                functions: items.start.min(functions)..items.end.min(functions),
                values: items.start.max(functions) - functions..items.end.max(functions) - functions,
                weight,
            });
        }
        plan
    }

    /// `groups`, in runs of about `target`: which items of the program each
    /// is (functions first, then values), and its weight.
    ///
    /// A run ends after a definition whose name says so: one that hashes to
    /// less than the definition's weight, out of `target`, which is one
    /// definition in a `target` of weight or so. A run that would be very
    /// short goes on to the next such definition. Nothing in that looks
    /// back further than the run, so after a change the runs are the same
    /// as before from the first end that both have.
    ///
    /// A run that comes out long, more than a quarter over `target`, is
    /// shared out the same way within itself, by definitions twice as likely
    /// to end a run (`level`), and so on: what a change moves then is inside
    /// that run. Only a run no definition would end, after four rounds of
    /// that, is cut by weight.
    ///
    /// How long is long decides what a change costs at worst, since the
    /// object it lands in is compiled again whole. It was two of `target`:
    /// a change in an object that size took the compiler a fifth to a
    /// quarter more work than it does now (1454 to 1223 million instructions
    /// in elm-charts, 1784 to 1335 in elm-geometry), for a third more
    /// objects and 3% and 0.2% more work building everything. Lower still
    /// (`target` itself) did nothing more for those changes.
    fn share(groups: &[Group], target: usize, level: u32, runs: &mut Vec<(std::ops::Range<usize>, usize)>) {
        let (Some(first), Some(last)) = (groups.first(), groups.last()) else { return };
        let (least, most) = (target / 4, target + target / 4);
        let total: usize = groups.iter().map(|group| group.weight).sum();
        if total <= most || groups.len() == 1 {
            runs.push((first.items.start..last.items.end, total));
            return;
        }
        let by_weight = level > 4;
        let mut ends = Vec::new();
        let mut filled = 0;
        for (at, group) in groups.iter().enumerate() {
            filled += group.weight;
            let ended = match by_weight {
                true => filled >= target,
                false => filled >= least && group.hash % (target as u64) < (group.weight as u64) << level,
            };
            if ended {
                ends.push(at + 1);
                filled = 0;
            }
        }
        // What is left after the last end is a run too, or, of very little,
        // part of the last.
        if filled > 0 {
            if filled < least && !ends.is_empty() {
                ends.pop();
            }
            ends.push(groups.len());
        }
        let mut start = 0;
        for end in ends {
            match by_weight {
                true => {
                    let run = &groups[start..end];
                    runs.push((
                        run[0].items.start..run[run.len() - 1].items.end,
                        run.iter().map(|group| group.weight).sum(),
                    ));
                }
                false => Plan::share(&groups[start..end], target, level + 1, runs),
            }
            start = end;
        }
    }
}

/// A top-level definition with what was lifted out of it, for `Plan::share`:
/// which items of the program it is, how much there is of it, and what its
/// name hashes to.
struct Group {
    items: std::ops::Range<usize>,
    weight: usize,
    hash: u64,
}

impl Group {
    fn of(items: std::ops::Range<usize>, root: &str, weights: &[usize]) -> Group {
        let weight = weights[items.clone()].iter().sum();
        Group { items, weight, hash: crate::cache::hash_str(root) }
    }
}

/// The functions and the top-level values an expression names, of this
/// program's: what a module that holds the expression has to declare, and
/// what its object is compiled against.
#[derive(Default)]
struct Mentions<'a> {
    functions: std::collections::BTreeSet<&'a str>,
    values: std::collections::BTreeSet<&'a str>,
}

impl<'a> Mentions<'a> {
    fn of(program: &'a Program, unit: &Unit) -> Mentions<'a> {
        let mut mentions = Mentions::default();
        for function in &program.functions[unit.functions.clone()] {
            mentions.add(&function.body);
        }
        for value in &program.values[unit.values.clone()] {
            mentions.add(&value.body);
        }
        mentions
    }

    fn add(&mut self, expr: &'a Expr) {
        match expr {
            Expr::Closure { function, .. } | Expr::CallDirect { function, .. } => {
                self.functions.insert(function);
            }
            Expr::GlobalValue(name) => {
                self.values.insert(name);
            }
            _ => {}
        }
        for child in expr.children() {
            self.add(child);
        }
    }
}

/// Where the objects of a project's programs are kept from one build to the
/// next, each under a number that is all it was compiled from (`Kept::key`).
struct Kept {
    dir: PathBuf,
    /// What every object here depends on: this compiler, the level of
    /// optimization, the machine, and every switch in the environment.
    base: u64,
}

/// How much of what `Kept` holds that the build did not use is left there:
/// what the last few changes replaced, for when one of them is undone, or
/// another program of the project is built.
const KEPT_UNUSED: u64 = 64 << 20;

impl Kept {
    fn at(kept: &Path, opt: OptLevel) -> Option<Kept> {
        let dir = kept.join(env!("ALM_LINK_INPUTS_ID")).join("objects");
        std::fs::create_dir_all(&dir).ok()?;
        let cpu = TargetMachine::get_host_cpu_name();
        let features = TargetMachine::get_host_cpu_features();
        let level = match opt {
            OptLevel::Debug => "debug",
            OptLevel::Release => "release",
        };
        let base = crate::cache::fingerprint(&[
            ("target", "native object"),
            ("level", level),
            ("cpu", &cpu.to_string_lossy()),
            ("features", &features.to_string_lossy()),
        ]);
        Some(Kept { dir, base })
    }

    /// The number of an object: of everything its module is generated from.
    /// That is what the object owns, as the lowered program has it (written
    /// out the way `{:?}` writes it, which leaves nothing out), and of each
    /// function of another object that it names, what a call is compiled
    /// against: how many parameters it has and which of them its second way
    /// in takes as doubles. Nothing else of the program gets into the
    /// module: `Codegen::emit_share` declares what is listed here and no
    /// more, so there is nothing else it could ask about.
    ///
    /// Two numbers of 64 bits, since an object taken for another is a wrong
    /// program and nothing would say so.
    fn key(&self, program: &Program, plan: &Plan, unit: &Unit, mentions: &Mentions) -> String {
        use std::fmt::Write;
        use std::hash::Hasher;
        struct Feed(std::hash::DefaultHasher, std::hash::DefaultHasher);
        impl Write for Feed {
            fn write_str(&mut self, text: &str) -> std::fmt::Result {
                self.0.write(text.as_bytes());
                self.1.write(text.as_bytes());
                Ok(())
            }
        }
        let mut feed = Feed(std::hash::DefaultHasher::new(), std::hash::DefaultHasher::new());
        feed.1.write_u8(1);
        let _ = write!(feed, "{:016x} {}\0", self.base, unit.name);
        for function in &program.functions[unit.functions.clone()] {
            let _ = write!(feed, "{:?}\0", function);
        }
        for value in &program.values[unit.values.clone()] {
            let _ = write!(feed, "{:?}\0", value);
        }
        for name in &mentions.functions {
            let at = plan.index[name];
            if !unit.functions.contains(&at) {
                let _ = write!(feed, "{name} {} {:?}\0", program.functions[at].params.len(), plan.doubles[at]);
            }
        }
        format!("{:016x}{:016x}", feed.0.finish(), feed.1.finish())
    }

    /// Whether an object is here; and if it is, it is from now on among the
    /// newest here, which keeps it from being cleared away (`tidy`) by a
    /// build of another of the project's programs that is going on.
    fn has(&self, object: &Path) -> bool {
        std::fs::File::options()
            .write(true)
            .open(object)
            .is_ok_and(|file| file.set_modified(std::time::SystemTime::now()).is_ok())
    }

    /// The build is over and these are the objects it used. Of the others
    /// the oldest go, down to `KEPT_UNUSED` bytes of them, and so does what
    /// a build that never finished left half written.
    fn tidy(&self, used: &[PathBuf]) {
        let now = std::time::SystemTime::now();
        let stale = |path: &Path, modified: std::time::SystemTime| {
            path.extension().is_some_and(|extension| extension == "tmp")
                && now.duration_since(modified).is_ok_and(|age| age.as_secs() > 3600)
        };
        let used: std::collections::HashSet<&PathBuf> = used.iter().collect();
        let Ok(entries) = std::fs::read_dir(&self.dir) else { return };
        let mut unused: Vec<(std::time::SystemTime, u64, PathBuf)> = entries
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                let found = entry.metadata().ok()?;
                let modified = found.modified().unwrap_or(std::time::UNIX_EPOCH);
                if stale(&path, modified) {
                    let _ = std::fs::remove_file(&path);
                    return None;
                }
                (!used.contains(&path)).then(|| (modified, found.len(), path))
            })
            .collect();
        unused.sort();
        let mut left: u64 = unused.iter().map(|(_, size, _)| size).sum();
        for (_, size, path) in unused {
            if left <= KEPT_UNUSED {
                break;
            }
            let _ = std::fs::remove_file(path);
            left -= size;
        }
    }
}

/// A function the generator writes for itself (`Codegen::helper`, `alloc`)
/// is `internal`, and each object has its own copy. One by this name is a
/// sequence written once that is to end up in place wherever it is called,
/// but only after the optimizer has been over the program: see `optimize`.
const LATE: &[u8] = b"alm.late.";

/// What runs after LLVM's own pipeline in an optimized build, once the
/// `LATE` helpers have been marked to be inlined: the inlining, and enough
/// to tidy up where each one went in (a constant argument folded, a block
/// that only led to the next one joined to it).
const LATE_PASSES: &str = "always-inline,function(instcombine,simplifycfg),globaldce";

/// LLVM's optimization pipeline over `module` (inlining, mem2reg, GVN, ...),
/// and then the `LATE` helpers put in place.
///
/// The helpers are why this is two steps. Reading a Float out of a value
/// word is twenty instructions in five blocks, and generated code is full of
/// it: written in place, it was nearly half of all the blocks of a geometry
/// library, and the optimizer went over each of them a dozen times to find
/// nothing. Called, it is one instruction that the optimizer knows only
/// reads; it is put in place afterwards, and what the program runs is the
/// same instructions as before.
fn optimize(module: &Module, context: &Context, machine: &TargetMachine, opt: OptLevel) -> Result<(), String> {
    let options = inkwell::passes::PassBuilderOptions::create;
    module.run_passes(opt.pass_pipeline(), machine, options()).map_err(|e| e.to_string())?;
    if opt != OptLevel::Release {
        return Ok(());
    }
    let kind = |name: &str| inkwell::attributes::Attribute::get_named_enum_kind_id(name);
    let mut late = false;
    for function in module.get_functions() {
        if function.count_basic_blocks() > 0 && function.get_name().to_bytes().starts_with(LATE) {
            function.remove_enum_attribute(AttributeLoc::Function, kind("noinline"));
            function.add_attribute(AttributeLoc::Function, context.create_enum_attribute(kind("alwaysinline"), 0));
            late = true;
        }
    }
    if late {
        module.run_passes(LATE_PASSES, machine, options()).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// A program as several objects, and where they are.
///
/// Nearly all of a native build is LLVM, and nearly all of that takes one
/// function at a time: so a program of any size is shared out between
/// threads (`Plan`), and each generates its share as a module of its own,
/// optimizes it and compiles it. LLVM keeps a module and everything in it to
/// one thread, which is why a share is a module from the start: what the
/// others define is declared in it, and a reference to it is then a
/// reference to the object that does define it. So what would be local to a
/// program that is one module (`internal`) is visible between its objects
/// here, hidden so no further than that; and what a record is told by, the
/// array of its fields' names, is one array whichever objects mention it
/// (`Codegen::shape`).
///
/// With somewhere to keep them (`kept`), an object is compiled once for as
/// long as what it is compiled from stays the same: before a thread
/// generates a share it works out the share's number (`Kept::key`), and an
/// object by that number is the share's object. After a change to a program
/// that is so for all but the one or two shares the change is in. One more
/// object, the root, is made every time and is next to nothing: the
/// top-level values, and the two functions the runtime starts a program by,
/// which call on every share for its constants and its values.
///
/// What is given up is what the optimizer does between two functions that
/// are now in different objects, which is to put one inside the other. For
/// what this generator writes that is very little: the 34 programs of
/// `compute-bench`, each cut in four, ran 0.2% more instructions. The
/// functions that are written to be inlined, the generator's own helpers
/// (`Codegen::helper`), are in every object.
///
/// `ALM_DUMP_IR` leaves each optimized module beside its object, as
/// `program.<n>.ll`; `ALM_DUMP_IR_PRE` each as it was generated, as
/// `program.<n>.pre.ll`. (Nothing is kept or taken from what is kept then.)
/// With `ALM_TIMING`, `ALM_TIMING_UNITS` lists the weight of every share.
fn emit_units(
    program: &Program,
    plan: &Plan,
    opt: OptLevel,
    build_dir: &Path,
    kept: Option<&Kept>,
    stages: &mut Stages,
) -> Result<Vec<PathBuf>, String> {
    // One job for each share, the largest first, and one for the root.
    let units = plan.units.len();
    let mut jobs: Vec<usize> = (0..units).collect();
    jobs.sort_by_key(|&unit| std::cmp::Reverse(plan.units[unit].weight));
    jobs.push(units);
    let jobs = &jobs;
    // Each thread takes the next job nobody has taken.
    let next = std::sync::atomic::AtomicUsize::new(0);
    let next = &next;
    let threads = crate::project::job_threads(jobs.len());
    let emitted: Vec<Result<Vec<(usize, PathBuf, Spent)>, String>> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(move || {
                    let mut done = Vec::new();
                    loop {
                        let job = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(&unit) = jobs.get(job) else { return Ok(done) };
                        let (object, spent) = emit_unit(program, plan, unit, opt, build_dir, kept)?;
                        done.push((unit, object, spent));
                    }
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().unwrap_or_else(|_| Err("a code generation thread panicked".to_string())))
            .collect()
    });
    let mut spent = Spent::default();
    let mut longest: f64 = 0.0;
    let mut compiled = 0;
    let mut objects: Vec<(usize, PathBuf)> = Vec::new();
    for result in emitted {
        for (unit, object, took) in result? {
            objects.push((unit, object));
            longest = longest.max(took.emit + took.optimize + took.object);
            compiled += usize::from(!took.kept);
            spent.emit += took.emit;
            spent.optimize += took.optimize;
            spent.object += took.object;
        }
    }
    // In an order that is the same every time, for the linker.
    objects.sort();
    let objects: Vec<PathBuf> = objects.into_iter().map(|(_, object)| object).collect();
    stages.done("units");
    if std::env::var_os("ALM_TIMING_UNITS").is_some() {
        let mut weights: Vec<usize> = plan.units.iter().map(|unit| unit.weight).collect();
        weights.sort();
        stages.notes.push(format!("unit weights: {weights:?}"));
    }
    stages.notes.push(format!(
        "{} units (of a weight of {}), {compiled} of them compiled, on {threads} threads, of whose time: emit {:.0} ms, optimize {:.0} ms, object {:.0} ms; the longest unit {longest:.0} ms",
        units + 1, plan.weight, spent.emit, spent.optimize, spent.object
    ));
    Ok(objects)
}

/// What a thread spent on a share of the program, in milliseconds:
/// generating it (or finding that it need not be), optimizing, and writing
/// the object; and whether the object was there already.
#[derive(Default)]
struct Spent {
    emit: f64,
    optimize: f64,
    object: f64,
    kept: bool,
}

/// One job of `emit_units`: the object of the share `unit` of the plan, or,
/// past the last of them, the root's. Where the object is.
fn emit_unit(
    program: &Program,
    plan: &Plan,
    unit: usize,
    opt: OptLevel,
    build_dir: &Path,
    kept: Option<&Kept>,
) -> Result<(PathBuf, Spent), String> {
    let mut since = std::time::Instant::now();
    let mut lap = || {
        let now = std::time::Instant::now();
        let took = (now - since).as_secs_f64() * 1e3;
        since = now;
        took
    };
    let mut spent = Spent::default();
    let share = plan.units.get(unit).map(|share| (share, Mentions::of(program, share)));
    let named = match unit < plan.units.len() {
        true => format!("program.{unit}.o"),
        false => "program.root.o".to_string(),
    };
    // Where the object is to be in the end, and where it is written: one
    // that is kept is moved into place whole, since another build of the
    // project may be reading what is kept, or writing the same object.
    let (object, written) = match (&share, kept) {
        (Some((share, mentions)), Some(kept)) => {
            let key = kept.key(program, plan, share, mentions);
            let object = kept.dir.join(format!("{key}.o"));
            if kept.has(&object) {
                spent.emit = lap();
                spent.kept = true;
                return Ok((object, spent));
            }
            let written = kept.dir.join(format!("{key}.{}.tmp", std::process::id()));
            (object, written)
        }
        _ => (build_dir.join(&named), build_dir.join(&named)),
    };
    let context = Context::create();
    let mut cg = Codegen::new(&context, true);
    match &share {
        Some((share, mentions)) => cg.emit_share(program, plan, share, mentions),
        None => cg.emit_root(program, plan),
    }
    let module = &cg.module;
    module
        .verify()
        .map_err(|e| format!("internal error: generated invalid LLVM IR:\n{}", e))?;
    let (triple, machine) = host_machine(opt)?;
    module.set_triple(&triple);
    module.set_data_layout(&machine.get_target_data().get_data_layout());
    if std::env::var_os("ALM_DUMP_IR_PRE").is_some() {
        let _ = module.print_to_file(build_dir.join(&named).with_extension("pre.ll"));
    }
    spent.emit = lap();
    optimize(module, &context, &machine, opt)?;
    spent.optimize = lap();
    if std::env::var_os("ALM_DUMP_IR").is_some() {
        let _ = module.print_to_file(build_dir.join(&named).with_extension("ll"));
    }
    machine
        .write_to_file(module, FileType::Object, &written)
        .map_err(|e| e.to_string())?;
    if written != object {
        if let Err(e) = std::fs::rename(&written, &object) {
            let _ = std::fs::remove_file(&written);
            return Err(format!("could not keep {}: {}", object.display(), e));
        }
    }
    spent.object = lap();
    Ok((object, spent))
}

/// The name of the function that makes the constants of one of a program's
/// objects (`Codegen::emit_constants`), which is the object's alone.
fn constants_of(unit: &Unit) -> String {
    format!("init.constants.of.{}", unit.name)
}

/// The name of the function that works out a top-level value.
fn init_of(value: &str) -> String {
    format!("init.{value}")
}

/// Removes the transient build dir when the build ends (success or error),
/// unless `keep` is set (ALM_DUMP_IR) so the dumped IR survives.
struct BuildDirGuard {
    dir: PathBuf,
    keep: bool,
}

impl Drop for BuildDirGuard {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

fn run_linker(linker: &str, args: &[&Path]) -> Result<(), String> {
    let result = Command::new(linker)
        .args(args)
        .output()
        .map_err(|e| format!("could not run {}: {}", linker, e))?;
    if !result.status.success() {
        return Err(format!(
            "linking failed:\n{}",
            String::from_utf8_lossy(&result.stderr)
        ));
    }
    Ok(())
}

/// What the runtime adds to the sign and exponent of a double before rotating
/// them to the bottom of the word as its tag: `FIMM_SHIFT` in
/// `native_runtime.rs`, which says which floats are their own value word.
const FIMM_SHIFT: u64 = 2305 << 52;

/// Where a record's fields start, from the record: behind the runtime's
/// `Value`, a name (a pointer to its text) and a value word for each. The
/// runtime checks that this is so when it is compiled (`rt_record_new`). A
/// tuple's items are in the same place, a value word each (`tuple_of`).
const RECORD_FIELDS_AT: u64 = 56;

/// A constructor: the byte that says the `Value` is one, and where its index
/// and its first argument are in it. The other arguments are behind it, at
/// `RECORD_FIELDS_AT`. The runtime's `Value` is laid out as C would (so these
/// follow from its declaration), and checks all of it when a program starts
/// (`ctor_layout_check`).
const CTOR_TAG: u64 = 10;
const CTOR_INDEX_AT: u64 = 16;
const CTOR_ARG0_AT: u64 = 24;

/// A record (`Value::Record` in the runtime, which checks all of this when it
/// starts: `record_layout_check`): its number, how many fields it has four
/// bytes in, then the names of its fields, one array for every record of a
/// shape, and then the value of each field in order of name. It is never
/// smaller than a `Value`.
const RECORD_TAG: u64 = 12;
const RECORD_NAMES_AT: u64 = 8;
const RECORD_VALUES_AT: u64 = 16;
const VALUE_SIZE: u64 = 56;

fn record_size(fields: usize) -> u64 {
    (RECORD_VALUES_AT + 8 * fields as u64).max(VALUE_SIZE)
}

/// A record of more fields than this is copied by `memcpy`, and not a field
/// at a time.
const RECORD_COPY_INLINE: usize = 16;

/// A closure: the byte that says the `Value` is one, where its function is,
/// and where the two counts are that say how many arguments it takes and how
/// many it has (read as one word: it takes `n` and has none where that word
/// is `n`). The runtime checks these too when a program starts
/// (`closure_layout_check`).
const CLOSURE_TAG: u64 = 11;
const CLOSURE_FUNC_AT: u64 = 8;
const CLOSURE_COUNTS_AT: u64 = 16;

/// A list chunk: the byte that says the `Value` is one, and where in it are
/// its backing, the index of its first element there, how many it has, and
/// the chunk after it. The backing's elements are at the address its second
/// word holds. The runtime checks all of this (`list_layout_check`).
const LIST_TAG: u64 = 7;
const LIST_DATA_AT: u64 = 8;
const LIST_OFF_AT: u64 = 16;
const LIST_LEN_AT: u64 = 20;
const LIST_NEXT_AT: u64 = 24;
const LBACK_ITEMS_AT: u64 = 8;

/// A runtime function's return shape.
enum Ret {
    /// A value word (i64).
    Value,
    Void,
    Bool,
    /// A double.
    Float,
}

/// A runtime function parameter type.
#[derive(Clone, Copy)]
enum Ty {
    /// A value word (i64) — the universal representation of an Elm value.
    Val,
    /// A real pointer (string data, ctor/field name, closure fn, arg array).
    P,
    I64,
    I32,
    F64,
    I1,
}

/// A local variable: an SSA value (i64), or a stack slot (alloca) loaded on
/// each use (tail-loop parameters). One known to be a `Float` and used in
/// arithmetic is held as a double: see `float_expr`.
#[derive(Clone, Copy)]
enum Binding<'ctx> {
    Reg(IntValue<'ctx>),
    Slot(PointerValue<'ctx>),
    /// A Float that is only a double: its value word is made where one is
    /// asked for.
    Float(FloatValue<'ctx>),
    /// A tail-loop parameter that is a Float: a stack slot holding a double.
    FloatSlot(PointerValue<'ctx>),
    /// A Float parameter: the value word it came as, and the double it is.
    Both(IntValue<'ctx>, FloatValue<'ctx>),
}

/// What generated code has found out about the records it holds, where it
/// is: that one is of a shape (the names it points to are the ones its type
/// gives it), and what a field of one is. A record never changes, so what
/// was found out of one stays so; what is asked is only whether the finding
/// out came before, on every way here.
#[derive(Default, Clone)]
struct Known<'ctx> {
    shapes: HashMap<IntValue<'ctx>, PointerValue<'ctx>>,
    fields: HashMap<(IntValue<'ctx>, u32), IntValue<'ctx>>,
}

impl<'ctx> Known<'ctx> {
    fn is_empty(&self) -> bool {
        self.shapes.is_empty() && self.fields.is_empty()
    }

    /// Room for one more thing to know: not much is kept, since all of it
    /// is copied wherever the code forks.
    fn room(&mut self) {
        if self.shapes.len() + self.fields.len() >= 96 {
            self.shapes.clear();
            self.fields.clear();
        }
    }
}

/// What `Codegen::aside` put aside.
struct Aside<'ctx> {
    at: Option<inkwell::basic_block::BasicBlock<'ctx>>,
    function: Option<FunctionValue<'ctx>>,
    known: Known<'ctx>,
    known_in: Option<inkwell::basic_block::BasicBlock<'ctx>>,
}

struct Codegen<'ctx> {
    ctx: &'ctx Context,
    module: Module<'ctx>,
    /// Whether this is the module of one of several objects of the program
    /// (`Plan`), and not of a program that is a single module.
    shared: bool,
    builder: Builder<'ctx>,
    /// A second builder kept at the current function's entry block, so all
    /// `alloca`s land there and never grow the stack inside a tail loop.
    entry_builder: Builder<'ctx>,

    ptr_t: PointerType<'ctx>,
    i64_t: IntType<'ctx>,
    i32_t: IntType<'ctx>,
    i1_t: IntType<'ctx>,
    f64_t: FloatType<'ctx>,

    runtime: HashMap<&'static str, FunctionValue<'ctx>>,
    functions: HashMap<String, FunctionValue<'ctx>>,
    arities: HashMap<String, usize>,
    globals: HashMap<String, GlobalValue<'ctx>>,
    externs: HashMap<String, GlobalValue<'ctx>>,
    strings: HashMap<String, PointerValue<'ctx>>,
    cstrings: HashMap<String, PointerValue<'ctx>>,
    /// The one value of each constructor without arguments, made on first
    /// use: a global holding its value word, 0 until then.
    nullaries: HashMap<(String, u32), GlobalValue<'ctx>>,
    /// See `plain_closure`.
    plain_closures: HashMap<String, GlobalValue<'ctx>>,
    /// See `literal`.
    literals: HashMap<String, GlobalValue<'ctx>>,
    /// Whether a call through a function value and a step of a list cursor
    /// are done here or left to the runtime: `ALM_NO_INLINE_APPLY` and
    /// `ALM_NO_INLINE_CURSOR`, for telling which of the two a fault is in
    /// (and `ALM_ARG_CHECK` sees only the calls the runtime makes).
    inline_apply: bool,
    inline_cursor: bool,
    /// The functions that are entered on doubles (`emit_function`), with
    /// which of their parameters are (`doubles_of`).
    workers: HashMap<String, (FunctionValue<'ctx>, Vec<bool>)>,
    /// The parameters of the loop being emitted that are Int words every
    /// time round (`steady_ints`), and whether any loop is to have such
    /// (`ALM_NO_STEADY_INTS`).
    steady: HashSet<String>,
    steady_loops: bool,
    /// The names of the fields of each shape of record the program makes, in
    /// order: a constant array that every record of the shape points to.
    shapes: HashMap<Vec<String>, PointerValue<'ctx>>,
    /// See `field_name`.
    field_names: HashMap<String, PointerValue<'ctx>>,
    /// The function that allocates (`alloc`), once there is one, and whether
    /// records are made and read here at all (`ALM_NO_INLINE_RECORD`).
    alloc_fn: Option<FunctionValue<'ctx>>,
    inline_record: bool,
    /// The functions that stand for a sequence generated code is full of
    /// (`helper`), by name; which of them is being written, if one is; and
    /// whether there are to be any (`ALM_NO_HELPERS`: every sequence in
    /// place, as it was).
    helpers: HashMap<&'static str, FunctionValue<'ctx>>,
    helping: bool,
    /// Whether the values that are made once (a string literal, a
    /// constructor without arguments, the closure of a function that has
    /// captured nothing) are all made when the program starts
    /// (`emit_constants`), and not each where it is first come to
    /// (`ALM_LAZY_CONSTANTS`, as it was).
    eager_constants: bool,
    use_helpers: bool,
    /// What is known of the records in hand where code is being generated
    /// (`known`), for the block `known_in`, and what has been said to hold
    /// where each of some blocks begins (`carry_to`). `ALM_NO_KNOWN_RECORD`
    /// has nothing remembered.
    known: Known<'ctx>,
    known_in: Option<inkwell::basic_block::BasicBlock<'ctx>>,
    carried: HashMap<inkwell::basic_block::BasicBlock<'ctx>, Known<'ctx>>,
    know_records: bool,

    // Per-function state.
    cur_fn: Option<FunctionValue<'ctx>>,
    locals: HashMap<String, Binding<'ctx>>,
    /// The stack slots of a tail-recursive function's parameters, and
    /// whether each holds a double (`Binding::FloatSlot`).
    slots: Vec<(PointerValue<'ctx>, bool)>,
    loop_bb: Option<inkwell::basic_block::BasicBlock<'ctx>>,
    blk_id: usize,
}

impl<'ctx> Codegen<'ctx> {
    fn new(ctx: &'ctx Context, shared: bool) -> Self {
        let module = ctx.create_module("alm");
        let ptr_t = ctx.ptr_type(AddressSpace::default());
        let mut cg = Codegen {
            ctx,
            module,
            shared,
            builder: ctx.create_builder(),
            entry_builder: ctx.create_builder(),
            ptr_t,
            i64_t: ctx.i64_type(),
            i32_t: ctx.i32_type(),
            i1_t: ctx.bool_type(),
            f64_t: ctx.f64_type(),
            runtime: HashMap::new(),
            functions: HashMap::new(),
            arities: HashMap::new(),
            globals: HashMap::new(),
            externs: HashMap::new(),
            strings: HashMap::new(),
            cstrings: HashMap::new(),
            nullaries: HashMap::new(),
            plain_closures: HashMap::new(),
            literals: HashMap::new(),
            inline_apply: std::env::var_os("ALM_NO_INLINE_APPLY").is_none(),
            inline_cursor: std::env::var_os("ALM_NO_INLINE_CURSOR").is_none(),
            workers: HashMap::new(),
            steady: HashSet::new(),
            steady_loops: std::env::var_os("ALM_NO_STEADY_INTS").is_none(),
            shapes: HashMap::new(),
            field_names: HashMap::new(),
            alloc_fn: None,
            helpers: HashMap::new(),
            helping: false,
            eager_constants: std::env::var_os("ALM_LAZY_CONSTANTS").is_none(),
            use_helpers: std::env::var_os("ALM_NO_HELPERS").is_none(),
            inline_record: std::env::var_os("ALM_NO_INLINE_RECORD").is_none(),
            known: Known::default(),
            known_in: None,
            carried: HashMap::new(),
            know_records: std::env::var_os("ALM_NO_KNOWN_RECORD").is_none(),
            cur_fn: None,
            locals: HashMap::new(),
            slots: Vec::new(),
            loop_bb: None,
            blk_id: 0,
        };
        cg.declare_runtime();
        cg
    }

    fn declare_runtime(&mut self) {
        use Ret::*;
        use Ty::*;
        let table: &[(&'static str, Ret, &[Ty])] = &[
            ("rt_int", Value, &[I64]),
            ("rt_float", Value, &[F64]),
            ("rt_num", Float, &[Val]),
            ("rt_chr", Value, &[I32]),
            ("rt_str", Value, &[P, I64]),
            ("rt_ctor", Value, &[P, I32, I32, P]),
            ("rt_ctor1", Value, &[P, I32, Val]),
            ("rt_ctor2", Value, &[P, I32, Val, Val]),
            ("rt_ctor3", Value, &[P, I32, Val, Val, Val]),
            ("rt_list", Value, &[I32, P]),
            ("rt_tuple", Value, &[I32, P]),
            ("rt_tuple2", Value, &[Val, Val]),
            ("rt_tuple3", Value, &[Val, Val, Val]),
            ("rt_closure", Value, &[P, I32, I32, P]),
            ("rt_closure_set", Void, &[Val, I32, Val]),
            ("rt_apply", Value, &[Val, I32, P]),
            ("rt_apply1", Value, &[Val, Val]),
            ("rt_apply2", Value, &[Val, Val, Val]),
            ("rt_apply3", Value, &[Val, Val, Val, Val]),
            ("rt_closure1", Value, &[P, I32, Val]),
            ("rt_closure2", Value, &[P, I32, Val, Val]),
            ("rt_record_new", Value, &[I32]),
            ("rt_record_set", Void, &[Val, I32, P, Val]),
            ("rt_record_clone", Value, &[Val]),
            ("rt_record_replace", Void, &[Val, P, Val]),
            ("rt_access", Value, &[Val, P]),
            ("rt_record_adopt", Void, &[Val, P, Val]),
            ("rt_access_at", Value, &[Val, P, P]),
            ("rt_record_replace_at", Void, &[Val, P, Val, P]),
            ("rt_ctor_arg", Value, &[Val, I32]),
            ("rt_tuple_item", Value, &[Val, I32]),
            ("rt_list_head", Value, &[Val]),
            ("rt_list_tail", Value, &[Val]),
            ("rt_is_true", Bool, &[Val]),
            ("rt_is_ctor", Bool, &[Val, I32]),
            ("rt_is_bool", Bool, &[Val, I1]),
            ("rt_is_int", Bool, &[Val, I64]),
            ("rt_is_chr", Bool, &[Val, I32]),
            ("rt_is_str", Bool, &[Val, P, I64]),
            ("rt_is_cons", Bool, &[Val]),
            ("rt_is_nil", Bool, &[Val]),
            ("rt_add", Value, &[Val, Val]),
            ("rt_sub", Value, &[Val, Val]),
            ("rt_mul", Value, &[Val, Val]),
            ("rt_fdiv", Value, &[Val, Val]),
            ("rt_idiv", Value, &[Val, Val]),
            ("rt_pow", Value, &[Val, Val]),
            ("rt_neg", Value, &[Val]),
            ("rt_eq", Value, &[Val, Val]),
            ("rt_neq", Value, &[Val, Val]),
            ("rt_lt", Value, &[Val, Val]),
            ("rt_le", Value, &[Val, Val]),
            ("rt_gt", Value, &[Val, Val]),
            ("rt_ge", Value, &[Val, Val]),
            ("rt_append", Value, &[Val, Val]),
            ("rt_append_n", Value, &[I32, P]),
            ("rt_cons", Value, &[Val, Val]),
            ("rt_crash", Void, &[P]),
        ];
        for (name, ret, params) in table {
            let param_types: Vec<_> = params.iter().map(|t| self.meta_type(*t)).collect();
            let fn_type = match ret {
                Ret::Value => self.i64_t.fn_type(&param_types, false),
                Ret::Bool => self.i1_t.fn_type(&param_types, false),
                Ret::Void => self.ctx.void_type().fn_type(&param_types, false),
                Ret::Float => self.f64_t.fn_type(&param_types, false),
            };
            let f = self.module.add_function(name, fn_type, Some(Linkage::External));
            self.runtime.insert(name, f);
        }
        // These two only read: the double of a Float that is allocated, and a
        // field looked up by name. Saying so lets the optimizer keep what it
        // knows of memory across a call of one, which is the way seldom gone
        // at every read of a Float and every read of a field: without it, a
        // record was asked its shape again after each field read from it.
        // (`memory(read)`: a read, 1, of each of the three kinds of memory
        // the attribute tells apart, two bits to each.)
        let reads = self
            .ctx
            .create_enum_attribute(inkwell::attributes::Attribute::get_named_enum_kind_id("memory"), 0b01_01_01);
        for name in ["rt_num", "rt_access"] {
            self.runtime[name].add_attribute(AttributeLoc::Function, reads);
        }
        // Singleton values loaded directly by generated code (i64 words).
        for name in ["rt_true_v", "rt_false_v", "rt_unit_v"] {
            let g = self.module.add_global(self.i64_t, None, name);
            self.externs.insert(name.to_string(), g);
        }
    }

    fn meta_type(&self, t: Ty) -> inkwell::types::BasicMetadataTypeEnum<'ctx> {
        match t {
            Ty::Val => self.i64_t.into(),
            Ty::P => self.ptr_t.into(),
            Ty::I64 => self.i64_t.into(),
            Ty::I32 => self.i32_t.into(),
            Ty::F64 => self.f64_t.into(),
            Ty::I1 => self.i1_t.into(),
        }
    }

    // MODULE ASSEMBLY

    /// Something that would be local to the program (`internal`) but that
    /// more than one of its objects mentions, when it is in several: one
    /// defines it and the others declare it, and it is seen that far and no
    /// further.
    fn among_units(&self, value: GlobalValue<'ctx>) {
        if self.shared {
            value.set_linkage(Linkage::External);
            value.set_visibility(inkwell::GlobalVisibility::Hidden);
        } else {
            value.set_linkage(Linkage::Internal);
        }
    }

    /// A function of the program's, declared: itself, and its second way in
    /// if it has one (`doubles`). Whether it is defined here too is for
    /// `emit_function` to say.
    fn declare_function(&mut self, f: &Function, doubles: Option<&Vec<bool>>) {
        self.arities.insert(f.name.clone(), f.params.len());
        // Values are i64 words.
        let params = vec![self.i64_t.into(); f.params.len()];
        let fn_type = self.i64_t.fn_type(&params, false);
        let fv = self.module.add_function(&f.name, fn_type, Some(Linkage::External));
        if self.shared {
            fv.as_global_value().set_visibility(inkwell::GlobalVisibility::Hidden);
        }
        self.functions.insert(f.name.clone(), fv);
        // For a function that does arithmetic on a parameter that is a
        // Float, a second way in, that takes it as a double.
        if let Some(doubles) = doubles {
            let params: Vec<inkwell::types::BasicMetadataTypeEnum> = doubles
                .iter()
                .map(|double| if *double { self.f64_t.into() } else { self.i64_t.into() })
                .collect();
            let fv = self.module.add_function(
                &format!("{}$$double", f.name),
                self.i64_t.fn_type(&params, false),
                None,
            );
            self.among_units(fv.as_global_value());
            self.workers.insert(f.name.clone(), (fv, doubles.clone()));
        }
    }

    /// The global a top-level value is kept in, declared, and if `here`
    /// defined: nothing, until the program starts.
    fn declare_value(&mut self, name: &str, here: bool) {
        let g = self.module.add_global(self.i64_t, None, name);
        if here {
            g.set_initializer(&self.i64_t.const_zero());
        }
        self.among_units(g);
        self.globals.insert(name.to_string(), g);
    }

    /// The function that works out a top-level value, declared, and if
    /// there is a `body` defined.
    fn init_function(&mut self, value: &str, body: Option<&Expr>) -> FunctionValue<'ctx> {
        let fv = self.module.add_function(&init_of(value), self.i64_t.fn_type(&[], false), None);
        self.among_units(fv.as_global_value());
        if let Some(body) = body {
            self.emit_body(fv, body, &[], 0, false, &[], None);
        }
        fv
    }

    /// The function that makes the constants of an object, declared.
    fn constants_function(&mut self, name: &str) -> FunctionValue<'ctx> {
        let fv = self.module.add_function(name, self.ctx.void_type().fn_type(&[], false), None);
        self.among_units(fv.as_global_value());
        fv
    }

    /// The module of a program that is one module: all of it.
    fn emit_program(&mut self, program: &Program, plan: &Plan) {
        // Forward-declare every user function so calls can reference them.
        for (f, doubles) in program.functions.iter().zip(&plan.doubles) {
            self.declare_function(f, doubles.as_ref());
        }
        for value in &program.values {
            self.declare_value(&value.name, true);
        }
        for f in &program.functions {
            self.emit_function(f);
        }
        // Each global value initializes in its own function.
        let inits: Vec<(FunctionValue<'ctx>, String)> = program
            .values
            .iter()
            .map(|value| (self.init_function(&value.name, Some(&value.body)), value.name.clone()))
            .collect();
        let constants = self.constants_function("init.constants");
        self.emit_init(&[constants], &inits);
        self.emit_main(program.main.as_deref());
        self.emit_constants(constants);
    }

    /// The module of one object of a program that is several (`share`):
    /// its functions, the functions that work out its values, and its
    /// constants. Of the rest of the program it declares what it mentions
    /// (`mentions`) and nothing else: the object's number, by which it is
    /// kept and found again, was made from just that (`Kept::key`), and what
    /// is not declared here cannot be asked about by mistake.
    fn emit_share(&mut self, program: &Program, plan: &Plan, share: &Unit, mentions: &Mentions) {
        for at in share.functions.clone() {
            self.declare_function(&program.functions[at], plan.doubles[at].as_ref());
        }
        for name in &mentions.functions {
            let at = plan.index[name];
            if !share.functions.contains(&at) {
                self.declare_function(&program.functions[at], plan.doubles[at].as_ref());
            }
        }
        for name in &mentions.values {
            self.declare_value(name, false);
        }
        for f in &program.functions[share.functions.clone()] {
            self.emit_function(f);
        }
        for value in &program.values[share.values.clone()] {
            self.init_function(&value.name, Some(&value.body));
        }
        let constants = self.constants_function(&constants_of(share));
        self.emit_constants(constants);
    }

    /// The module of the root object of a program that is several: the
    /// top-level values, and the two functions the runtime starts a program
    /// by, which have every other object make its constants and then work
    /// out each value in turn.
    fn emit_root(&mut self, program: &Program, plan: &Plan) {
        for value in &program.values {
            self.declare_value(&value.name, true);
        }
        let constants: Vec<FunctionValue<'ctx>> =
            plan.units.iter().map(|unit| self.constants_function(&constants_of(unit))).collect();
        let inits: Vec<(FunctionValue<'ctx>, String)> = program
            .values
            .iter()
            .map(|value| (self.init_function(&value.name, None), value.name.clone()))
            .collect();
        self.emit_init(&constants, &inits);
        self.emit_main(program.main.as_deref());
    }

    /// `init.constants` makes every value of which the program has one: each
    /// string literal, each constructor without arguments, the closure of
    /// each function that is passed around having captured nothing. A use of
    /// one is then a read of the global it is kept in, which the collector
    /// scans as a root.
    ///
    /// A program in several objects has such a function in each
    /// (`constants_of`), for the constants that object mentions: each object
    /// has its own `"px"`, which nothing can tell from another's.
    ///
    /// It also has the runtime make the kernel globals the object reads,
    /// which must come after every function of the object has been emitted:
    /// what it reads is known by then and not before.
    ///
    /// Each used to be made where it was first come to, so that every use
    /// asked first whether it had been: a load, a test and two more blocks
    /// around a call, a couple of thousand times over in a charting library,
    /// for the optimizer to go over and the code generator to lay out. Making
    /// a few thousand strings takes a program a fraction of a millisecond.
    fn emit_constants(&mut self, constants: FunctionValue<'ctx>) {
        /// What is to be made: a string, a constructor without arguments,
        /// the closure of a function.
        enum Constant {
            Text(String),
            Nullary(String, u32),
            Plain(String),
        }
        let mut wanted: Vec<(Constant, inkwell::values::GlobalValue<'ctx>)> = Vec::new();
        if self.eager_constants {
            // In an order that is the same every time: the tables are not.
            let mut literals: Vec<_> = self.literals.iter().map(|(text, global)| (text.clone(), *global)).collect();
            literals.sort_by(|a, b| a.0.cmp(&b.0));
            wanted.extend(literals.into_iter().map(|(text, global)| (Constant::Text(text), global)));
            let mut nullaries: Vec<_> = self.nullaries.iter().map(|(key, global)| (key.clone(), *global)).collect();
            nullaries.sort_by(|a, b| a.0.cmp(&b.0));
            wanted.extend(nullaries.into_iter().map(|((name, index), global)| (Constant::Nullary(name, index), global)));
            let mut plain: Vec<_> = self.plain_closures.iter().map(|(function, global)| (function.clone(), *global)).collect();
            plain.sort_by(|a, b| a.0.cmp(&b.0));
            wanted.extend(plain.into_iter().map(|(function, global)| (Constant::Plain(function), global)));
        }
        // A function for every so many of them, and `init.constants` to call
        // each: all in one, a program's two thousand were a single block
        // that took the code generator of a `--dev` build as long as the
        // rest of the object it was in.
        const TOGETHER: usize = 128;
        let mut parts = Vec::new();
        for (i, chunk) in wanted.chunks(TOGETHER).enumerate() {
            let part = self.module.add_function(
                &format!("init.constants.{i}"),
                self.ctx.void_type().fn_type(&[], false),
                Some(Linkage::Internal),
            );
            self.cur_fn = Some(part);
            let block = self.ctx.append_basic_block(part, "entry");
            self.builder.position_at_end(block);
            for (constant, global) in chunk {
                let null = self.ptr_t.const_null();
                let made = match constant {
                    Constant::Text(text) => {
                        let (ptr, len) = self.string_data(text);
                        self.call_val("rt_str", &[ptr.into(), self.i64_t.const_int(len, false).into()])
                    }
                    Constant::Nullary(name, index) => {
                        let name_ptr = self.cstring(name);
                        self.call_val(
                            "rt_ctor",
                            &[name_ptr.into(), self.i32c(*index).into(), self.i32c(0).into(), null.into()],
                        )
                    }
                    Constant::Plain(function) => {
                        let arity = self.arities[function] as u32;
                        let fn_ptr = self.functions[function].as_global_value().as_pointer_value();
                        self.call_val(
                            "rt_closure",
                            &[fn_ptr.into(), self.i32c(arity).into(), self.i32c(0).into(), null.into()],
                        )
                    }
                };
                self.builder.build_store(global.as_pointer_value(), made).unwrap();
            }
            self.builder.build_return(None).unwrap();
            parts.push(part);
        }
        self.cur_fn = Some(constants);
        let block = self.ctx.append_basic_block(constants, "entry");
        self.builder.position_at_end(block);
        // The kernel globals this object reads (`foreign`) are made by the
        // runtime as each object that reads one asks, here: `rtg$List$map`
        // makes `$List$map` if nothing has. That a program asks for the ones
        // it names is what lets the linker leave the other kernels out, and
        // is why nothing may read one that did not come by `foreign`.
        let mut kernels: Vec<&String> = self.externs.keys().filter(|symbol| symbol.starts_with('$')).collect();
        kernels.sort();
        let made = self.ctx.void_type().fn_type(&[], false);
        for symbol in kernels {
            let name = format!("rtg{symbol}");
            let function = self
                .module
                .get_function(&name)
                .unwrap_or_else(|| self.module.add_function(&name, made, Some(Linkage::External)));
            self.builder.build_call(function, &[], "").unwrap();
        }
        for part in parts {
            self.builder.build_call(part, &[], "").unwrap();
        }
        self.builder.build_return(None).unwrap();
    }

    /// `alm_init` makes the program's constants (`emit_constants`), every
    /// object's, then runs each global value's initializer in order and
    /// stores the result into its global.
    fn emit_init(&mut self, constants: &[FunctionValue<'ctx>], inits: &[(FunctionValue<'ctx>, String)]) {
        let fv = self.module.add_function(
            "alm_init",
            self.ctx.void_type().fn_type(&[], false),
            Some(Linkage::External),
        );
        let block = self.ctx.append_basic_block(fv, "entry");
        self.builder.position_at_end(block);
        for constants in constants {
            self.builder.build_call(*constants, &[], "").unwrap();
        }
        for (init_fn, global_name) in inits {
            let value = self
                .builder
                .build_call(*init_fn, &[], "v")
                .unwrap()
                .try_as_basic_value()
                .left()
                .unwrap()
                .into_int_value();
            let global = self.globals[global_name];
            self.builder
                .build_store(global.as_pointer_value(), value)
                .unwrap();
        }
        self.builder.build_return(None).unwrap();
    }

    /// `alm_main` returns the entry module's `main` value, or 0.
    fn emit_main(&mut self, main: Option<&str>) {
        let fv = self.module.add_function(
            "alm_main",
            self.i64_t.fn_type(&[], false),
            Some(Linkage::External),
        );
        let block = self.ctx.append_basic_block(fv, "entry");
        self.builder.position_at_end(block);
        let result = match main {
            Some(name) => self
                .builder
                .build_load(self.i64_t, self.globals[name].as_pointer_value(), "main")
                .unwrap()
                .into_int_value(),
            None => self.i64_t.const_zero(),
        };
        self.builder.build_return(Some(&result)).unwrap();
    }

    /// A function. Its parameters are value words, as every caller that has
    /// it only as a value takes them to be. One that does arithmetic on a
    /// parameter that is a Float is two functions: the body, taking that
    /// parameter as a double, which is what a call that names the function
    /// calls, with the double it worked out and no value word made of it
    /// (`Expr::CallDirect`); and the function of value words, which reads the
    /// doubles out of them and hands on.
    ///
    /// A loop with parameters that are Ints every time round if they are the
    /// first time (`steady_ints`) is emitted twice as well: once asking each
    /// word what it is wherever it is used, as any function does, and once
    /// asking those parameters as the loop is entered and never again, which
    /// is the one that is called, and goes to the other if the answer is no.
    fn emit_function(&mut self, function: &Function) {
        let fv = self.functions[&function.name];
        let word = |i: usize| fv.get_nth_param(i as u32).unwrap().into_int_value();
        let worker = self.workers.get(&function.name).cloned();
        if let Some((worker, doubles)) = &worker {
            self.cur_fn = Some(fv);
            let entry = self.ctx.append_basic_block(fv, "entry");
            self.builder.position_at_end(entry);
            let mut handed: Vec<BasicMetadataValueEnum> = Vec::with_capacity(doubles.len());
            for (i, double) in doubles.iter().enumerate() {
                handed.push(if *double { self.number(word(i)).into() } else { word(i).into() });
            }
            let call = self.builder.build_call(*worker, &handed, "body").unwrap();
            call.set_tail_call(true);
            let result = call.try_as_basic_value().left().unwrap().into_int_value();
            self.builder.build_return(Some(&result)).unwrap();
        }
        let body_fn = worker.as_ref().map_or(fv, |(worker, _)| *worker);
        let params_of = |this: &Self, of: FunctionValue<'ctx>| -> Vec<(String, Param<'ctx>)> {
            function
                .params
                .iter()
                .enumerate()
                .map(|(i, name)| {
                    let given = of.get_nth_param(i as u32).unwrap();
                    let param = match &worker {
                        Some((_, doubles)) if doubles[i] => Param::Double(given.into_float_value()),
                        Some(_) => Param::Word(given.into_int_value()),
                        None => {
                            let float = i >= function.captures
                                && function.floats.contains(name)
                                && used_as_float(&function.body, name);
                            let _ = this;
                            if float {
                                Param::WordOfDouble(given.into_int_value())
                            } else {
                                Param::Word(given.into_int_value())
                            }
                        }
                    };
                    (name.clone(), param)
                })
                .collect()
        };
        let steady = if self.steady_loops { steady_ints(function) } else { Vec::new() };
        if steady.is_empty() {
            let params = params_of(self, body_fn);
            self.emit_body(body_fn, &function.body, &params, function.captures, function.tail_recursive, &[], None);
            return;
        }
        let any = self.module.add_function(
            &format!("{}$$any", body_fn.get_name().to_string_lossy()),
            body_fn.get_type(),
            Some(Linkage::Internal),
        );
        for name in ["cold", "noinline"] {
            let kind = inkwell::attributes::Attribute::get_named_enum_kind_id(name);
            any.add_attribute(AttributeLoc::Function, self.ctx.create_enum_attribute(kind, 0));
        }
        let params = params_of(self, any);
        self.emit_body(any, &function.body, &params, function.captures, function.tail_recursive, &[], None);
        let params = params_of(self, body_fn);
        self.emit_body(
            body_fn,
            &function.body,
            &params,
            function.captures,
            function.tail_recursive,
            &steady,
            Some(any),
        );
    }

    /// Emit a function body. `params` pairs each parameter name with its
    /// incoming value; the first `captures` are closure captures. When
    /// `tail_recursive`, the non-capture parameters get stack slots and
    /// the body runs in a loop block that `TailCall` re-enters. A parameter
    /// that is a Float the body does arithmetic on is held as a double: the
    /// one it came as, or read out of its value word once, here. The
    /// parameters named in `steady` are taken to be Int words all through,
    /// which they are asked for here: if one is not, `otherwise` is called
    /// with what this was, and its answer is the answer.
    #[allow(clippy::too_many_arguments)]
    fn emit_body(
        &mut self,
        fv: FunctionValue<'ctx>,
        body: &Expr,
        params: &[(String, Param<'ctx>)],
        captures: usize,
        tail_recursive: bool,
        steady: &[String],
        otherwise: Option<FunctionValue<'ctx>>,
    ) {
        self.cur_fn = Some(fv);
        self.known = Known::default();
        self.known_in = None;
        self.carried.clear();
        self.locals.clear();
        self.slots.clear();
        self.steady.clear();
        self.loop_bb = None;

        let entry = self.ctx.append_basic_block(fv, "entry");
        self.entry_builder.position_at_end(entry);

        // Between the entry block, which is the allocas, and the loop: where
        // a Float parameter is read as a double.
        let init = self.ctx.append_basic_block(fv, "init");
        let first = self.ctx.append_basic_block(fv, "start");
        if tail_recursive {
            self.loop_bb = Some(first);
        }

        self.builder.position_at_end(init);
        if let Some(otherwise) = otherwise {
            let mut all: Option<IntValue<'ctx>> = None;
            for (name, param) in &params[captures..] {
                if let (true, Param::Word(word)) = (steady.contains(name), param) {
                    all = Some(match all {
                        Some(so_far) => self.builder.build_and(so_far, *word, "all").unwrap(),
                        None => *word,
                    });
                    self.steady.insert(name.clone());
                }
            }
            if let Some(all) = all {
                let low = self.builder.build_and(all, self.i64_t.const_int(1, false), "low").unwrap();
                let ints = self
                    .builder
                    .build_int_compare(IntPredicate::NE, low, self.i64_t.const_zero(), "ints")
                    .unwrap();
                let go = self.ctx.append_basic_block(fv, "ints");
                let leave = self.ctx.append_basic_block(fv, "others");
                self.branch(ints, go, leave, true);

                self.builder.position_at_end(leave);
                let handed: Vec<BasicMetadataValueEnum> = params
                    .iter()
                    .map(|(_, param)| match param {
                        Param::Word(word) | Param::WordOfDouble(word) => (*word).into(),
                        Param::Double(double) => (*double).into(),
                    })
                    .collect();
                let call = self.builder.build_call(otherwise, &handed, "any").unwrap();
                call.set_tail_call(true);
                let result = call.try_as_basic_value().left().unwrap().into_int_value();
                self.builder.build_return(Some(&result)).unwrap();

                self.builder.position_at_end(go);
            }
        }
        for (i, (name, param)) in params.iter().enumerate() {
            let in_loop = tail_recursive && i >= captures;
            let binding = match *param {
                Param::Word(word) if in_loop => {
                    let slot = self.entry_builder.build_alloca(self.i64_t, name).unwrap();
                    self.entry_builder.build_store(slot, word).unwrap();
                    self.slots.push((slot, false));
                    Binding::Slot(slot)
                }
                Param::Word(word) => Binding::Reg(word),
                Param::WordOfDouble(word) if !in_loop => Binding::Both(word, self.number(word)),
                Param::Double(double) if !in_loop => Binding::Float(double),
                Param::WordOfDouble(_) | Param::Double(_) => {
                    let double = match *param {
                        Param::WordOfDouble(word) => self.number(word),
                        Param::Double(double) => double,
                        Param::Word(_) => unreachable!(),
                    };
                    let slot = self.entry_builder.build_alloca(self.f64_t, name).unwrap();
                    self.builder.build_store(slot, double).unwrap();
                    self.slots.push((slot, true));
                    Binding::FloatSlot(slot)
                }
            };
            self.locals.insert(name.clone(), binding);
        }
        self.builder.build_unconditional_branch(first).unwrap();

        self.builder.position_at_end(first);
        if let Some(value) = self.gen(body) {
            self.builder.build_return(Some(&value)).unwrap();
        }

        // Close the entry block now that every alloca has been placed.
        self.entry_builder.build_unconditional_branch(init).unwrap();
    }

    // HELPERS

    /// What is known of records where code is being generated now. It is
    /// known of the block being written, from where it was found out to the
    /// end of that block; a block begins with nothing known unless it was
    /// said what holds there (`carry_to`).
    fn known(&mut self) -> &mut Known<'ctx> {
        let here = self.builder.get_insert_block();
        if self.known_in != here {
            self.known = here.and_then(|block| self.carried.remove(&block)).unwrap_or_default();
            self.known_in = here;
        }
        &mut self.known
    }

    /// What is known here is known in `block` too. To be said only of a
    /// block that nothing reaches but by way of here: the two arms of a
    /// test made here, and the block they meet in.
    fn carry_to(&mut self, block: inkwell::basic_block::BasicBlock<'ctx>) {
        let known = self.known();
        if !known.is_empty() {
            let known = known.clone();
            self.carried.insert(block, known);
        }
    }

    /// `record` is of `shape` from here on.
    fn know_shape(&mut self, record: IntValue<'ctx>, shape: PointerValue<'ctx>) {
        if self.know_records {
            let known = self.known();
            known.room();
            known.shapes.insert(record, shape);
        }
    }

    /// The field at `place` of `record` is `value`.
    fn know_field(&mut self, record: IntValue<'ctx>, place: u32, value: IntValue<'ctx>) {
        if self.know_records {
            let known = self.known();
            known.room();
            known.fields.insert((record, place), value);
        }
    }

    /// `record`, whose type gives it the fields `shape` names, as a record
    /// of that shape (see the runtime's `rt_record_adopt`): asked of it once,
    /// and known from there on.
    fn shaped(&mut self, record: IntValue<'ctx>, shape: &[crate::ir::Name]) -> PointerValue<'ctx> {
        let names: Vec<&str> = shape.iter().map(|name| name.as_str()).collect();
        let expected = self.shape(&names);
        if self.known().shapes.get(&record) == Some(&expected) {
            return expected;
        }
        let found = self.load_ptr_at(record, RECORD_NAMES_AT, "names");
        let same = self
            .builder
            .build_int_compare(IntPredicate::EQ, found, expected, "shape")
            .unwrap();
        let adopt = self.block("adopt");
        let done = self.block("shaped");
        self.carry_to(done);
        self.branch(same, done, adopt, true);
        self.builder.position_at_end(adopt);
        let n = self.i64_t.const_int(names.len() as u64, false);
        self.call_void("rt_record_adopt", &[record.into(), expected.into(), n.into()]);
        self.builder.build_unconditional_branch(done).unwrap();
        self.builder.position_at_end(done);
        self.know_shape(record, expected);
        expected
    }

    /// The field at `place` of `record`, which is of the shape its type
    /// gives it: read from its place, once.
    fn field(&mut self, record: IntValue<'ctx>, place: u32) -> IntValue<'ctx> {
        if let Some(&value) = self.known().fields.get(&(record, place)) {
            return value;
        }
        let value = self.load_at(record, RECORD_VALUES_AT + 8 * place as u64, self.i64_t, "field");
        self.know_field(record, place, value);
        value
    }

    fn block(&mut self, base: &str) -> inkwell::basic_block::BasicBlock<'ctx> {
        self.blk_id += 1;
        self.ctx
            .append_basic_block(self.cur_fn.unwrap(), &format!("{}{}", base, self.blk_id))
    }

    /// An entry-block alloca for an i64 value slot.
    fn alloca(&self, name: &str) -> PointerValue<'ctx> {
        self.entry_builder.build_alloca(self.i64_t, name).unwrap()
    }

    /// Call a runtime function returning a value word (i64).
    fn call_val(&self, name: &str, args: &[BasicMetadataValueEnum<'ctx>]) -> IntValue<'ctx> {
        self.builder
            .build_call(self.runtime[name], args, "c")
            .unwrap()
            .try_as_basic_value()
            .left()
            .unwrap()
            .into_int_value()
    }

    /// Call a runtime function returning a boolean word (i1). Same lowering as
    /// [`Self::call_val`]; the distinct name documents the semantic return type
    /// at call sites.
    fn call_bool(&self, name: &str, args: &[BasicMetadataValueEnum<'ctx>]) -> IntValue<'ctx> {
        self.call_val(name, args)
    }

    fn call_void(&self, name: &str, args: &[BasicMetadataValueEnum<'ctx>]) {
        self.builder.build_call(self.runtime[name], args, "").unwrap();
    }

    /// A pointer to a stack array of the given value words (or null when
    /// empty), for the runtime's variadic-by-array entry points.
    fn value_array(&self, values: &[IntValue<'ctx>]) -> PointerValue<'ctx> {
        if values.is_empty() {
            return self.ptr_t.const_null();
        }
        let array_type = self.i64_t.array_type(values.len() as u32);
        let array = self.entry_builder.build_alloca(array_type, "args").unwrap();
        for (i, value) in values.iter().enumerate() {
            let slot = unsafe {
                self.builder
                    .build_in_bounds_gep(
                        array_type,
                        array,
                        &[self.i64_t.const_zero(), self.i64_t.const_int(i as u64, false)],
                        "arg",
                    )
                    .unwrap()
            };
            self.builder.build_store(slot, *value).unwrap();
        }
        array
    }

    /// A pointer to string literal data, plus its byte length.
    fn string_data(&mut self, text: &str) -> (PointerValue<'ctx>, u64) {
        let ptr = *self.strings.entry(text.to_string()).or_insert_with(|| {
            self.builder
                .build_global_string_ptr(text, "str")
                .unwrap()
                .as_pointer_value()
        });
        (ptr, text.len() as u64)
    }

    /// A pointer to a nul-terminated C string (field names, ctor names,
    /// crash messages).
    fn cstring(&mut self, text: &str) -> PointerValue<'ctx> {
        *self.cstrings.entry(text.to_string()).or_insert_with(|| {
            self.builder
                .build_global_string_ptr(text, "cstr")
                .unwrap()
                .as_pointer_value()
        })
    }

    /// The name of a record's field, as the runtime is given it: a C string.
    /// The runtime knows two names for the same by their being the same
    /// string before it compares them, so in a program of several objects
    /// each name is one string between them, like a shape (`shape`).
    fn field_name(&mut self, text: &str) -> PointerValue<'ctx> {
        if !self.shared {
            return self.cstring(text);
        }
        if let Some(name) = self.field_names.get(text) {
            return *name;
        }
        let bytes = self.ctx.const_string(text.as_bytes(), true);
        let global = self.module.add_global(bytes.get_type(), None, &format!("alm.field.{text}"));
        global.set_linkage(Linkage::LinkOnceODR);
        global.set_visibility(inkwell::GlobalVisibility::Hidden);
        global.set_constant(true);
        global.set_alignment(1);
        global.set_initializer(&bytes);
        let name = global.as_pointer_value();
        self.field_names.insert(text.to_string(), name);
        name
    }

    /// Load a foreign global holding a value word (i64).
    fn foreign(&mut self, symbol: &str) -> IntValue<'ctx> {
        let global = *self
            .externs
            .entry(symbol.to_string())
            .or_insert_with(|| self.module.add_global(self.i64_t, None, symbol));
        self.builder
            .build_load(self.i64_t, global.as_pointer_value(), "f")
            .unwrap()
            .into_int_value()
    }

    /// Declare (once) an exported kernel builtin `symbol` taking `argc`
    /// value words and returning a value word, for a direct call.
    fn builtin_fn(&mut self, symbol: &str, argc: usize) -> FunctionValue<'ctx> {
        if let Some(f) = self.module.get_function(symbol) {
            return f;
        }
        let params = vec![self.i64_t.into(); argc];
        let fn_type = self.i64_t.fn_type(&params, false);
        self.module
            .add_function(symbol, fn_type, Some(Linkage::External))
    }

    fn i32c(&self, n: u32) -> IntValue<'ctx> {
        self.i32_t.const_int(n as u64, false)
    }

    // EXPRESSIONS
    //
    // Returns `None` when the expression diverged (tail call or crash) and
    // the current block is already terminated.

    fn gen(&mut self, expr: &Expr) -> Option<IntValue<'ctx>> {
        match expr {
            // A number literal is its value word, known here: an Int `n` is
            // `2n + 1`, and a Float is its bits with the runtime's constant
            // added and the tag rotated to the bottom (see `FIMM_SHIFT`) —
            // unless that float is one of the few that live on the heap.
            Expr::Int(n) => Some(self.i64_t.const_int(((*n << 1) | 1) as u64, false)),
            Expr::Float(f) => {
                let word = f.to_bits().wrapping_add(FIMM_SHIFT).rotate_left(3);
                if word & 1 == 0 && word & 6 != 0 {
                    Some(self.i64_t.const_int(word, false))
                } else {
                    Some(self.call_val("rt_float", &[self.f64_t.const_float(*f).into()]))
                }
            }
            Expr::Chr(c) => Some(self.call_val("rt_chr", &[self.i32c(*c as u32).into()])),
            Expr::Str(s) => Some(self.literal(s)),
            Expr::Bool(b) => {
                let name = if *b { "rt_true_v" } else { "rt_false_v" };
                Some(self.foreign(name))
            }
            Expr::Unit => Some(self.foreign("rt_unit_v")),
            Expr::Local(name) => match self.locals[name] {
                Binding::Reg(value) | Binding::Both(value, _) => Some(value),
                Binding::Slot(slot) => Some(
                    self.builder
                        .build_load(self.i64_t, slot, name)
                        .unwrap()
                        .into_int_value(),
                ),
                Binding::Float(double) => Some(self.float_word(double)),
                Binding::FloatSlot(slot) => {
                    let double =
                        self.builder.build_load(self.f64_t, slot, name).unwrap().into_float_value();
                    Some(self.float_word(double))
                }
            },
            Expr::GlobalValue(name) => Some(
                self.builder
                    .build_load(self.i64_t, self.globals[name].as_pointer_value(), "g")
                    .unwrap()
                    .into_int_value(),
            ),
            Expr::Foreign { module, name } => {
                let symbol = format!("${}${}", module.as_str().replace('.', "$"), name);
                Some(self.foreign(&symbol))
            }
            Expr::Closure { function, captures } if captures.is_empty() => {
                Some(self.plain_closure(function))
            }
            Expr::Closure { function, captures } => {
                let caps = self.gen_all(captures)?;
                Some(self.closure_of(function, &caps))
            }
            // A function named here, given fewer arguments than it takes
            // (`List.map (add 1) xs`): the closure that applying it to them
            // would make, made here.
            Expr::CallClosure { function, args }
                if matches!(
                    &**function,
                    Expr::Closure { function: named, captures }
                        if captures.is_empty()
                            && !args.is_empty()
                            && args.len() < self.arities[named]
                ) =>
            {
                let Expr::Closure { function: named, .. } = &**function else { unreachable!() };
                let given = self.gen_all(args)?;
                Some(self.closure_of(named, &given))
            }
            // A function that takes doubles, given them as doubles.
            Expr::CallDirect { function, args } if self.workers.contains_key(function) => {
                let (worker, doubles) = self.workers[function].clone();
                let mut metas: Vec<BasicMetadataValueEnum> = Vec::with_capacity(args.len());
                for (arg, double) in args.iter().zip(&doubles) {
                    metas.push(if *double {
                        self.float_expr(arg)?.into()
                    } else {
                        self.gen(arg)?.into()
                    });
                }
                Some(
                    self.builder
                        .build_call(worker, &metas, "d")
                        .unwrap()
                        .try_as_basic_value()
                        .left()
                        .unwrap()
                        .into_int_value(),
                )
            }
            Expr::CallDirect { function, args } => {
                let args = self.gen_all(args)?;
                let metas: Vec<BasicMetadataValueEnum> = args.iter().map(|a| (*a).into()).collect();
                Some(
                    self.builder
                        .build_call(self.functions[function], &metas, "d")
                        .unwrap()
                        .try_as_basic_value()
                        .left()
                        .unwrap()
                        .into_int_value(),
                )
            }
            Expr::CallClosure { function, args } => {
                let f = self.gen(function)?;
                let args = self.gen_all(args)?;
                Some(self.apply(f, &args))
            }
            Expr::CallBuiltin { symbol, args }
                if args.len() == 2
                    && matches!(symbol.as_str(), "rtb$Basics$modBy" | "rtb$Basics$remainderBy") =>
            {
                let by = self.gen(&args[0])?;
                let n = self.gen(&args[1])?;
                let division = if symbol.as_str() == "rtb$Basics$modBy" {
                    Division::Modulo
                } else {
                    Division::Remainder
                };
                Some(self.divide(division, n, by))
            }
            // `not`: the other of the two Bools there are.
            Expr::CallBuiltin { symbol, args } if symbol == "rtk$Basics$not" && args.len() == 1 => {
                let flag = self.gen_cond(&args[0])?;
                let yes = self.foreign("rt_true_v");
                let no = self.foreign("rt_false_v");
                Some(self.builder.build_select(flag, no, yes, "not").unwrap().into_int_value())
            }
            // `abs`, `min` and `max` of Ints: a compare and a choice, where a
            // call was. Of anything else (Floats, and for the last two
            // whatever can be compared) the runtime's.
            Expr::CallBuiltin { symbol, args }
                if matches!(
                    (symbol.as_str(), args.len()),
                    ("rtk$Basics$abs", 1) | ("rtk$Basics$min", 2) | ("rtk$Basics$max", 2)
                ) =>
            {
                let function = self.builtin_fn(symbol, args.len());
                let args = self.gen_all(args)?;
                let mut both = args[0];
                for arg in &args[1..] {
                    both = self.builder.build_and(both, *arg, "both").unwrap();
                }
                let low = self.builder.build_and(both, self.i64_t.const_int(1, false), "low").unwrap();
                let ints = self
                    .builder
                    .build_int_compare(IntPredicate::NE, low, self.i64_t.const_zero(), "ints")
                    .unwrap();
                let quick = self.block("ints");
                let slow = self.block("others");
                let done = self.block("chosen");
                self.builder.build_conditional_branch(ints, quick, slow).unwrap();

                self.builder.position_at_end(quick);
                let chosen = match symbol.as_str() {
                    // The word of `-n` is 2 less the word of `n`.
                    "rtk$Basics$abs" => {
                        let negative = self
                            .builder
                            .build_int_compare(IntPredicate::SLT, args[0], self.i64_t.const_zero(), "negative")
                            .unwrap();
                        let negated = self
                            .builder
                            .build_int_sub(self.i64_t.const_int(2, false), args[0], "negated")
                            .unwrap();
                        self.builder.build_select(negative, negated, args[0], "abs").unwrap()
                    }
                    // The words of two Ints are in the order the Ints are.
                    // `min` is its first argument where that is the lesser,
                    // `max` its first unless that is the lesser.
                    "rtk$Basics$min" => {
                        let less = self
                            .builder
                            .build_int_compare(IntPredicate::SLT, args[0], args[1], "less")
                            .unwrap();
                        self.builder.build_select(less, args[0], args[1], "min").unwrap()
                    }
                    _ => {
                        let less = self
                            .builder
                            .build_int_compare(IntPredicate::SLT, args[0], args[1], "less")
                            .unwrap();
                        self.builder.build_select(less, args[1], args[0], "max").unwrap()
                    }
                }
                .into_int_value();
                self.builder.build_unconditional_branch(done).unwrap();

                self.builder.position_at_end(slow);
                let metas: Vec<BasicMetadataValueEnum> = args.iter().map(|a| (*a).into()).collect();
                let called = self
                    .builder
                    .build_call(function, &metas, "b")
                    .unwrap()
                    .try_as_basic_value()
                    .left()
                    .unwrap()
                    .into_int_value();
                self.builder.build_unconditional_branch(done).unwrap();

                self.builder.position_at_end(done);
                let phi = self.builder.build_phi(self.i64_t, "chosen").unwrap();
                phi.add_incoming(&[(&chosen, quick), (&called, slow)]);
                Some(phi.as_basic_value().into_int_value())
            }
            // A step of a list cursor: a load or two, done here.
            Expr::CallBuiltin { symbol, args }
                if self.inline_cursor
                    && matches!(
                        symbol.as_str(),
                        "rt_cur_head" | "rt_cur_next" | "rt_cur_off" | "rt_cur_end" | "rt_cur_norm"
                    ) =>
            {
                let args = self.gen_all(args)?;
                Some(match symbol.as_str() {
                    "rt_cur_head" => self.load_at(args[1], 0, self.i64_t, "head"),
                    "rt_cur_norm" => self.cursor_chunk(args[0]),
                    "rt_cur_next" => {
                        let next = self.load_at(args[0], LIST_NEXT_AT, self.i64_t, "next");
                        self.cursor_chunk(next)
                    }
                    "rt_cur_off" => self.cursor_bound(args[0], false),
                    _ => self.cursor_bound(args[0], true),
                })
            }
            Expr::CallBuiltin { symbol, args } => {
                let function = self.builtin_fn(symbol, args.len());
                let args = self.gen_all(args)?;
                let metas: Vec<BasicMetadataValueEnum> = args.iter().map(|a| (*a).into()).collect();
                Some(
                    self.builder
                        .build_call(function, &metas, "b")
                        .unwrap()
                        .try_as_basic_value()
                        .left()
                        .unwrap()
                        .into_int_value(),
                )
            }
            Expr::Prim { op, args, float, int } => self.prim(*op, args, *float, *int),
            Expr::Ctor { name, index, args } if args.is_empty() => {
                Some(self.nullary(name.as_str(), *index))
            }
            Expr::Ctor { name, index, args } => {
                let name_ptr = self.cstring(name.as_str());
                let args = self.gen_all(args)?;
                if let Some(direct) = ["rt_ctor1", "rt_ctor2", "rt_ctor3"].get(args.len() - 1) {
                    let mut all: Vec<BasicMetadataValueEnum<'ctx>> =
                        vec![name_ptr.into(), self.i32c(*index).into()];
                    all.extend(args.iter().map(|arg| BasicMetadataValueEnum::from(*arg)));
                    return Some(self.call_val(direct, &all));
                }
                let array = self.value_array(&args);
                Some(self.call_val(
                    "rt_ctor",
                    &[
                        name_ptr.into(),
                        self.i32c(*index).into(),
                        self.i32c(args.len() as u32).into(),
                        array.into(),
                    ],
                ))
            }
            Expr::List(items) => {
                let items = self.gen_all(items)?;
                let array = self.value_array(&items);
                Some(self.call_val(
                    "rt_list",
                    &[self.i32c(items.len() as u32).into(), array.into()],
                ))
            }
            Expr::Tuple(items) => {
                let items = self.gen_all(items)?;
                match items[..] {
                    [a, b] => return Some(self.call_val("rt_tuple2", &[a.into(), b.into()])),
                    [a, b, c] => {
                        return Some(self.call_val("rt_tuple3", &[a.into(), b.into(), c.into()]))
                    }
                    _ => {}
                }
                let array = self.value_array(&items);
                Some(self.call_val(
                    "rt_tuple",
                    &[self.i32c(items.len() as u32).into(), array.into()],
                ))
            }
            Expr::Record(fields) => {
                // The fields are laid out in order of name, whatever order
                // they are written (and evaluated) in: a record of a given
                // type has each field in one place, which is what lets a
                // read of one go straight there (`Expr::Access::at`).
                let mut names: Vec<&str> = fields.iter().map(|(name, _)| name.as_str()).collect();
                names.sort_unstable();
                if !self.inline_record {
                    let record =
                        self.call_val("rt_record_new", &[self.i32c(fields.len() as u32).into()]);
                    for (name, value) in fields.iter() {
                        let v = self.gen(value)?;
                        let place = names.binary_search(&name.as_str()).unwrap();
                        let name_ptr = self.field_name(name.as_str());
                        self.call_void(
                            "rt_record_set",
                            &[record.into(), self.i32c(place as u32).into(), name_ptr.into(), v.into()],
                        );
                    }
                    return Some(record);
                }
                // Every value first: working one out may allocate, and what
                // is allocated here is not a record until all of it is
                // written.
                let mut values = Vec::with_capacity(fields.len());
                for (name, value) in fields.iter() {
                    let place = names.binary_search(&name.as_str()).unwrap();
                    values.push((place, self.gen(value)?));
                }
                let shape = self.shape(&names);
                let record = self.record(fields.len(), shape);
                self.know_shape(record, shape);
                for (place, value) in values {
                    self.store_at(record, RECORD_VALUES_AT + 8 * place as u64, value.into());
                    self.know_field(record, place as u32, value);
                }
                Some(record)
            }
            Expr::Update { record, fields, at, shape } => {
                let base = self.gen(record)?;
                let typed = match (at, shape) {
                    (Some(places), Some(shape)) if self.inline_record => Some((places, shape)),
                    _ => None,
                };
                let Some((places, shape)) = typed else {
                    let clone = self.call_val("rt_record_clone", &[base.into()]);
                    for (name, value) in fields.iter() {
                        let v = self.gen(value)?;
                        let name_ptr = self.field_name(name.as_str());
                        let remembered = self.field_place();
                        self.call_void(
                            "rt_record_replace_at",
                            &[clone.into(), name_ptr.into(), v.into(), remembered.into()],
                        );
                    }
                    return Some(clone);
                };
                // The record's type says what fields it has, and so where each
                // is: the copy is made here, room for it, the fields that
                // stay, and the new ones in their places.
                let mut values = Vec::with_capacity(fields.len());
                for (_, value) in fields.iter() {
                    values.push(self.gen(value)?);
                }
                let expected = self.shaped(base, shape);
                let n = shape.len();
                let copy = self.record(n, expected);
                if n > RECORD_COPY_INLINE {
                    let from = self.address(base, RECORD_VALUES_AT);
                    let to = self.address(copy, RECORD_VALUES_AT);
                    let size = self.i64_t.const_int(8 * n as u64, false);
                    self.builder.build_memcpy(to, 8, from, 8, size).unwrap();
                } else {
                    for place in 0..n as u32 {
                        if !places.contains(&place) {
                            let kept = self.field(base, place);
                            self.store_at(copy, RECORD_VALUES_AT + 8 * place as u64, kept.into());
                            self.know_field(copy, place, kept);
                        }
                    }
                }
                self.know_shape(copy, expected);
                for (place, value) in places.iter().zip(&values) {
                    self.store_at(copy, RECORD_VALUES_AT + 8 * *place as u64, (*value).into());
                    self.know_field(copy, *place, *value);
                }
                Some(copy)
            }
            Expr::Access { record, field, at, shape } => {
                let r = self.gen(record)?;
                let typed = match (at, shape) {
                    (Some(place), Some(shape)) if self.inline_record => Some((*place, shape)),
                    _ => None,
                };
                let Some((place, shape)) = typed else {
                    let name_ptr = self.field_name(field.as_str());
                    let remembered = self.field_place();
                    return Some(self.call_val(
                        "rt_access_at",
                        &[r.into(), name_ptr.into(), remembered.into()],
                    ));
                };
                // The type says where the field is.
                self.shaped(r, shape);
                Some(self.field(r, place))
            }
            Expr::GetField { of, step } => {
                let v = self.gen(of)?;
                Some(match step {
                    // The pattern being matched is of this constructor, so
                    // `v` is one: its first argument is in it and the others
                    // are behind it.
                    Step::CtorArg(i) => {
                        let at = match i {
                            0 => CTOR_ARG0_AT,
                            i => RECORD_FIELDS_AT + 8 * (*i as u64 - 1),
                        };
                        self.load_at(v, at, self.i64_t, "arg")
                    }
                    // A tuple's items are behind it, like a record's fields:
                    // the pattern being matched is of a tuple, so `v` is one.
                    Step::TupleField(i) => {
                        let at = self.i64_t.const_int(RECORD_FIELDS_AT + 8 * *i as u64, false);
                        let at = self.builder.build_int_add(v, at, "item_at").unwrap();
                        let slot = self.builder.build_int_to_ptr(at, self.ptr_t, "item_slot").unwrap();
                        self.builder.build_load(self.i64_t, slot, "item").unwrap().into_int_value()
                    }
                    Step::ListHead => self.call_val("rt_list_head", &[v.into()]),
                    Step::ListTail => self.call_val("rt_list_tail", &[v.into()]),
                })
            }
            Expr::Let { name, value, body } => {
                // Arithmetic on Floats whose result is used in more of it
                // stays a double, and never becomes a value word on the way.
                let binding = if is_float_arithmetic(value) && self.wanted_as_double(body, name) {
                    Binding::Float(self.float_expr(value)?)
                } else {
                    Binding::Reg(self.gen(value)?)
                };
                let saved = self.locals.insert(name.clone(), binding);
                let result = self.gen(body);
                match saved {
                    Some(binding) => self.locals.insert(name.clone(), binding),
                    None => self.locals.remove(name),
                };
                result
            }
            Expr::LetRec { bindings, body } => {
                // Allocate every closure first (captures null), bind the
                // names, then patch the capture slots — they may reference
                // any of the bound names.
                let mut patches = Vec::new();
                for (name, value) in bindings {
                    match value {
                        Expr::Closure { function, captures } => {
                            let arity = self.arities[function] as u32;
                            let fn_ptr =
                                self.functions[function].as_global_value().as_pointer_value();
                            let closure = self.call_val(
                                "rt_closure",
                                &[
                                    fn_ptr.into(),
                                    self.i32c(arity).into(),
                                    self.i32c(captures.len() as u32).into(),
                                    self.ptr_t.const_null().into(),
                                ],
                            );
                            self.locals.insert(name.clone(), Binding::Reg(closure));
                            patches.push(Some((closure, captures.clone())));
                        }
                        other => {
                            let v = self.gen(other)?;
                            self.locals.insert(name.clone(), Binding::Reg(v));
                            patches.push(None);
                        }
                    }
                }
                for patch in patches {
                    if let Some((closure, captures)) = patch {
                        for (i, capture) in captures.iter().enumerate() {
                            let v = self.gen(capture)?;
                            self.call_void(
                                "rt_closure_set",
                                &[closure.into(), self.i32c(i as u32).into(), v.into()],
                            );
                        }
                    }
                }
                self.gen(body)
            }
            Expr::If {
                branches,
                otherwise,
            } => self.gen_if(branches, otherwise),
            Expr::Case {
                scrutinee,
                temp,
                branches,
            } => self.gen_case(scrutinee, temp, branches),
            Expr::TailCall { args } => {
                // Every new value is worked out before any is stored: each
                // may be made of the old ones. And of a new Float that is
                // arithmetic, the last operation is left until every other
                // has been done, so that nothing still reads the old value
                // where the new one is made, and the new one can be made in
                // the register the old one is in. Made earlier, it is made
                // elsewhere and copied in, and the copy is then one more
                // step in what each turn of the loop waits on the turn
                // before for: a sixth of the time of a turn, in a loop that
                // squares and adds. The operations are arithmetic on
                // doubles, with nothing to tell the order of them by.
                let slots = self.slots.clone();
                enum New<'ctx> {
                    Made(inkwell::values::BasicValueEnum<'ctx>),
                    Last(PrimOp, FloatValue<'ctx>, Option<FloatValue<'ctx>>),
                }
                let mut news: Vec<(PointerValue<'ctx>, New<'ctx>)> = Vec::with_capacity(args.len());
                for (arg, (slot, float)) in args.iter().zip(&slots) {
                    let new = match arg {
                        Expr::Prim { op, args: operands, float: true, .. }
                            if *float && is_float_arithmetic(arg) =>
                        {
                            let a = self.float_expr(&operands[0])?;
                            let b = match op {
                                PrimOp::Neg => None,
                                _ => Some(self.float_expr(&operands[1])?),
                            };
                            New::Last(*op, a, b)
                        }
                        _ if *float => New::Made(self.float_expr(arg)?.into()),
                        _ => New::Made(self.gen(arg)?.into()),
                    };
                    news.push((*slot, new));
                }
                let mut stores: Vec<(PointerValue<'ctx>, inkwell::values::BasicValueEnum<'ctx>)> =
                    Vec::with_capacity(news.len());
                for (slot, new) in news {
                    stores.push((
                        slot,
                        match new {
                            New::Made(value) => value,
                            New::Last(op, a, b) => self.float_op(op, a, b).into(),
                        },
                    ));
                }
                for (slot, value) in stores {
                    self.builder.build_store(slot, value).unwrap();
                }
                self.builder
                    .build_unconditional_branch(self.loop_bb.unwrap())
                    .unwrap();
                None
            }
            Expr::Crash(message) => {
                let msg = self.cstring(message);
                self.call_void("rt_crash", &[msg.into()]);
                self.builder.build_unreachable().unwrap();
                None
            }
            Expr::Word(word) => Some(self.i64_t.const_int(*word, false)),
            Expr::WordAdd(word, by) => {
                let word = self.gen(word)?;
                let by = self.i64_t.const_int(*by, false);
                Some(self.builder.build_int_add(word, by, "w").unwrap())
            }
            Expr::IfSame { left, right, then, otherwise } => {
                let left = self.gen(left)?;
                let right = self.gen(right)?;
                let flag = self
                    .builder
                    .build_int_compare(IntPredicate::EQ, left, right, "same")
                    .unwrap();
                let slot = self.alloca("same");
                let merge = self.block("merge");
                let then_bb = self.block("then");
                let else_bb = self.block("else");
                self.builder.build_conditional_branch(flag, then_bb, else_bb).unwrap();
                let mut merged = false;
                for (block, arm) in [(then_bb, then), (else_bb, otherwise)] {
                    self.builder.position_at_end(block);
                    if let Some(value) = self.gen(arm) {
                        self.builder.build_store(slot, value).unwrap();
                        self.builder.build_unconditional_branch(merge).unwrap();
                        merged = true;
                    }
                }
                self.finish_merge(merge, slot, merged)
            }
        }
    }

    fn gen_all(&mut self, exprs: &[Expr]) -> Option<Vec<IntValue<'ctx>>> {
        let mut out = Vec::with_capacity(exprs.len());
        for expr in exprs {
            out.push(self.gen(expr)?);
        }
        Some(out)
    }

    fn gen_if(
        &mut self,
        branches: &[(Expr, Expr)],
        otherwise: &Expr,
    ) -> Option<IntValue<'ctx>> {
        let slot = self.alloca("if");
        let merge = self.block("merge");
        let mut merged = false;

        for (i, (condition, branch)) in branches.iter().enumerate() {
            let flag = self.gen_cond(condition)?;
            let then_bb = self.block("then");
            let else_bb = self.block("else");
            // What the condition found out holds in both arms, and what the
            // first found out holds after the whole of it.
            self.carry_to(then_bb);
            self.carry_to(else_bb);
            if i == 0 {
                self.carry_to(merge);
            }
            self.builder
                .build_conditional_branch(flag, then_bb, else_bb)
                .unwrap();

            self.builder.position_at_end(then_bb);
            if let Some(value) = self.gen(branch) {
                self.builder.build_store(slot, value).unwrap();
                self.builder.build_unconditional_branch(merge).unwrap();
                merged = true;
            }
            self.builder.position_at_end(else_bb);
        }

        if let Some(value) = self.gen(otherwise) {
            self.builder.build_store(slot, value).unwrap();
            self.builder.build_unconditional_branch(merge).unwrap();
            merged = true;
        }

        self.finish_merge(merge, slot, merged)
    }

    fn gen_case(
        &mut self,
        scrutinee: &Expr,
        temp: &str,
        branches: &[Branch],
    ) -> Option<IntValue<'ctx>> {
        let value = self.gen(scrutinee)?;
        self.locals.insert(temp.to_string(), Binding::Reg(value));

        let slot = self.alloca("case");
        let merge = self.block("merge");
        let mut merged = false;

        for branch in branches {
            let next = self.block("next");
            for (subject, test) in &branch.tests {
                let s = self.gen(subject)?;
                if let Test::Bind(name) = test {
                    // Its name is its own, so that it stays bound after this
                    // branch gets in nobody's way.
                    self.locals.insert(name.clone(), Binding::Reg(s));
                    continue;
                }
                let flag = self.gen_test(s, test);
                let pass = self.block("pass");
                self.builder
                    .build_conditional_branch(flag, pass, next)
                    .unwrap();
                self.builder.position_at_end(pass);
            }

            let saved = self.locals.clone();
            for (name, path) in &branch.bindings {
                let bound = self.gen(path)?;
                self.locals.insert(name.clone(), Binding::Reg(bound));
            }
            if let Some(result) = self.gen(&branch.body) {
                self.builder.build_store(slot, result).unwrap();
                self.builder.build_unconditional_branch(merge).unwrap();
                merged = true;
            }
            self.locals = saved;
            self.builder.position_at_end(next);
        }

        // The lowered branch list always ends in a catch-all, so this
        // trailing fall-through is unreachable.
        self.builder.build_unreachable().unwrap();
        self.finish_merge(merge, slot, merged)
    }

    /// Wrap up an `if`/`case`: if any arm reached the merge block, load the
    /// result there; otherwise every arm diverged and the merge is dead.
    fn finish_merge(
        &mut self,
        merge: inkwell::basic_block::BasicBlock<'ctx>,
        slot: PointerValue<'ctx>,
        merged: bool,
    ) -> Option<IntValue<'ctx>> {
        self.builder.position_at_end(merge);
        if !merged {
            self.builder.build_unreachable().unwrap();
            return None;
        }
        Some(
            self.builder
                .build_load(self.i64_t, slot, "r")
                .unwrap()
                .into_int_value(),
        )
    }

    fn gen_test(&mut self, subject: IntValue<'ctx>, test: &Test) -> IntValue<'ctx> {
        match test {
            // A pointer (no low bits) to a constructor (its first byte) of
            // this index. Read here and not by the runtime, the tests of a
            // `case` are loads the optimizer makes once and switches on.
            Test::IsCtor { index, .. } => {
                let from = self.builder.get_insert_block().unwrap();
                let look = self.block("ctor");
                let done = self.block("tested");
                let low = self
                    .builder
                    .build_and(subject, self.i64_t.const_int(7, false), "low")
                    .unwrap();
                let pointer = self
                    .builder
                    .build_int_compare(IntPredicate::EQ, low, self.i64_t.const_zero(), "pointer")
                    .unwrap();
                self.builder.build_conditional_branch(pointer, look, done).unwrap();
                self.builder.position_at_end(look);
                let i8_t = self.ctx.i8_type();
                let i32_t = self.ctx.i32_type();
                let tag = self.load_at(subject, 0, i8_t, "tag");
                let found = self.load_at(subject, CTOR_INDEX_AT, i32_t, "index");
                let is_ctor = self
                    .builder
                    .build_int_compare(IntPredicate::EQ, tag, i8_t.const_int(CTOR_TAG, false), "is")
                    .unwrap();
                let is_this = self
                    .builder
                    .build_int_compare(
                        IntPredicate::EQ,
                        found,
                        i32_t.const_int(*index as u64, false),
                        "this",
                    )
                    .unwrap();
                let both = self.builder.build_and(is_ctor, is_this, "both").unwrap();
                self.builder.build_unconditional_branch(done).unwrap();
                self.builder.position_at_end(done);
                let phi = self.builder.build_phi(self.i1_t, "is_ctor").unwrap();
                phi.add_incoming(&[(&self.i1_t.const_zero(), from), (&both, look)]);
                phi.as_basic_value().into_int_value()
            }
            Test::IsBool(b) => self.call_bool(
                "rt_is_bool",
                &[subject.into(), self.i1_t.const_int(*b as u64, false).into()],
            ),
            // An Int is its value in the word, shifted over a low bit that
            // is set: the word of this one is the only word that is it.
            Test::IsInt(n) => {
                let word = self.i64_t.const_int(((*n << 1) | 1) as u64, false);
                self.builder.build_int_compare(IntPredicate::EQ, subject, word, "is_int").unwrap()
            }
            Test::IsChr(c) => {
                self.call_bool("rt_is_chr", &[subject.into(), self.i32c(*c as u32).into()])
            }
            Test::IsStr(s) => {
                let (ptr, len) = self.string_data(s);
                self.call_bool(
                    "rt_is_str",
                    &[subject.into(), ptr.into(), self.i64_t.const_int(len, false).into()],
                )
            }
            Test::IsCons => self.call_bool("rt_is_cons", &[subject.into()]),
            Test::IsNil => self.call_bool("rt_is_nil", &[subject.into()]),
            Test::Same(other) | Test::Differs(other) => {
                let other = self.gen(&Expr::Local(other.clone())).expect("a local is a value");
                let predicate = match test {
                    Test::Same(_) => IntPredicate::EQ,
                    _ => IntPredicate::NE,
                };
                self.builder.build_int_compare(predicate, subject, other, "same").unwrap()
            }
            Test::Bind(_) => unreachable!("a binding is not a test: gen_case takes it"),
        }
    }

    /// The value of a constructor without arguments (`Nothing`, `LT`, a leaf,
    /// a variant of an enumeration). It never changes and nothing tells two
    /// of them apart, so there is one, allocated the first time it is asked
    /// for and kept in a global — which the collector scans as a root. Every
    /// `Nothing` was an allocation of its own.
    fn nullary(&mut self, name: &str, index: u32) -> IntValue<'ctx> {
        let global = match self.nullaries.get(&(name.to_string(), index)) {
            Some(global) => *global,
            None => {
                let global = self.module.add_global(self.i64_t, None, "nullary");
                global.set_linkage(Linkage::Internal);
                global.set_initializer(&self.i64_t.const_zero());
                self.nullaries.insert((name.to_string(), index), global);
                global
            }
        };
        let cached = self
            .builder
            .build_load(self.i64_t, global.as_pointer_value(), "cached")
            .unwrap()
            .into_int_value();
        if self.eager_constants {
            return cached;
        }
        let made = self
            .builder
            .build_int_compare(IntPredicate::NE, cached, self.i64_t.const_zero(), "made")
            .unwrap();
        let from = self.builder.get_insert_block().unwrap();
        let make = self.block("make");
        let merge = self.block("nullary");
        self.builder.build_conditional_branch(made, merge, make).unwrap();

        self.builder.position_at_end(make);
        let name_ptr = self.cstring(name);
        let fresh = self.call_val(
            "rt_ctor",
            &[
                name_ptr.into(),
                self.i32c(index).into(),
                self.i32c(0).into(),
                self.ptr_t.const_null().into(),
            ],
        );
        self.builder.build_store(global.as_pointer_value(), fresh).unwrap();
        self.builder.build_unconditional_branch(merge).unwrap();

        self.builder.position_at_end(merge);
        let phi = self.builder.build_phi(self.i64_t, "ctor").unwrap();
        phi.add_incoming(&[(&cached, from), (&fresh, make)]);
        phi.as_basic_value().into_int_value()
    }

    /// Where a mention of a record's field found it last time: a word of the
    /// program's own, which the runtime reads and writes. The records one
    /// place in a program sees are nearly always of one type, made in one
    /// place, so the field is nearly always where it was, and a look there
    /// saves going through the record's names for it.
    fn field_place(&mut self) -> PointerValue<'ctx> {
        let global = self.module.add_global(self.i64_t, None, "at");
        global.set_linkage(Linkage::Internal);
        global.set_initializer(&self.i64_t.const_zero());
        global.as_pointer_value()
    }

    /// A string literal. A string is never changed, so there is one of each,
    /// made the first time the literal is come to and kept in a global that
    /// the collector scans as a root: `"px"` in a view was copied out of the
    /// program's data each time it was passed.
    fn literal(&mut self, text: &str) -> IntValue<'ctx> {
        let global = match self.literals.get(text) {
            Some(global) => *global,
            None => {
                let global = self.module.add_global(self.i64_t, None, "literal");
                global.set_linkage(Linkage::Internal);
                global.set_initializer(&self.i64_t.const_zero());
                self.literals.insert(text.to_string(), global);
                global
            }
        };
        let cached = self
            .builder
            .build_load(self.i64_t, global.as_pointer_value(), "cached")
            .unwrap()
            .into_int_value();
        if self.eager_constants {
            return cached;
        }
        let made = self
            .builder
            .build_int_compare(IntPredicate::NE, cached, self.i64_t.const_zero(), "made")
            .unwrap();
        let from = self.builder.get_insert_block().unwrap();
        let make = self.block("make");
        let merge = self.block("literal");
        self.builder.build_conditional_branch(made, merge, make).unwrap();

        self.builder.position_at_end(make);
        let (ptr, len) = self.string_data(text);
        let fresh =
            self.call_val("rt_str", &[ptr.into(), self.i64_t.const_int(len, false).into()]);
        self.builder.build_store(global.as_pointer_value(), fresh).unwrap();
        self.builder.build_unconditional_branch(merge).unwrap();

        self.builder.position_at_end(merge);
        let phi = self.builder.build_phi(self.i64_t, "str").unwrap();
        phi.add_incoming(&[(&cached, from), (&fresh, make)]);
        phi.as_basic_value().into_int_value()
    }

    /// `n // by`, `modBy by n` or `remainderBy by n`. Two Ints, divided by
    /// neither 0 nor -1 (what each of the three answers then is the
    /// runtime's to say), are divided here; by a literal, that is a multiply
    /// and a shift.
    fn divide(&mut self, division: Division, n: IntValue<'ctx>, by: IntValue<'ctx>) -> IntValue<'ctx> {
        let one = self.i64_t.const_int(1, false);
        let ints = self.both_ints(n, by);
        // The Int 0 is the word 1, and the Int -1 the word of all ones.
        let not_zero = self.builder.build_int_compare(IntPredicate::NE, by, one, "nz").unwrap();
        let not_minus = self
            .builder
            .build_int_compare(IntPredicate::NE, by, self.i64_t.const_all_ones(), "nm")
            .unwrap();
        let plain = self.builder.build_and(not_zero, not_minus, "plain").unwrap();
        let quick = self.builder.build_and(ints, plain, "quick").unwrap();
        let fast = self.block("ints");
        let slow = self.block("numbers");
        let merge = self.block("divided");
        self.builder.build_conditional_branch(quick, fast, slow).unwrap();

        self.builder.position_at_end(fast);
        let x = self.builder.build_right_shift(n, one, true, "x").unwrap();
        let y = self.builder.build_right_shift(by, one, true, "y").unwrap();
        let result = match division {
            Division::Quotient => self.builder.build_int_signed_div(x, y, "q").unwrap(),
            Division::Remainder => self.builder.build_int_signed_rem(x, y, "r").unwrap(),
            Division::Modulo => {
                // The remainder takes the sign of `n`; the modulus that of `by`.
                let r = self.builder.build_int_signed_rem(x, y, "r").unwrap();
                let zero = self.i64_t.const_zero();
                let some = self.builder.build_int_compare(IntPredicate::NE, r, zero, "some").unwrap();
                let signs = self.builder.build_xor(r, y, "signs").unwrap();
                let differ =
                    self.builder.build_int_compare(IntPredicate::SLT, signs, zero, "differ").unwrap();
                let adjust = self.builder.build_and(some, differ, "adjust").unwrap();
                let add = self.builder.build_select(adjust, y, zero, "add").unwrap().into_int_value();
                self.builder.build_int_add(r, add, "m").unwrap()
            }
        };
        let shifted = self.builder.build_left_shift(result, one, "shifted").unwrap();
        let quick_value = self.builder.build_or(shifted, one, "int").unwrap();
        let fast_end = self.builder.get_insert_block().unwrap();
        self.builder.build_unconditional_branch(merge).unwrap();

        self.builder.position_at_end(slow);
        let slow_value = match division {
            Division::Quotient => self.call_val("rt_idiv", &[n.into(), by.into()]),
            Division::Modulo | Division::Remainder => {
                let symbol = if division == Division::Modulo {
                    "rtb$Basics$modBy"
                } else {
                    "rtb$Basics$remainderBy"
                };
                let function = self.builtin_fn(symbol, 2);
                self.builder
                    .build_call(function, &[by.into(), n.into()], "b")
                    .unwrap()
                    .try_as_basic_value()
                    .left()
                    .unwrap()
                    .into_int_value()
            }
        };
        let slow_end = self.builder.get_insert_block().unwrap();
        self.builder.build_unconditional_branch(merge).unwrap();

        self.builder.position_at_end(merge);
        let phi = self.builder.build_phi(self.i64_t, "division").unwrap();
        phi.add_incoming(&[(&quick_value, fast_end), (&slow_value, slow_end)]);
        phi.as_basic_value().into_int_value()
    }

    /// A function that captures nothing, as a value: `List.map step xs` has
    /// `step` as one. Like a constructor without arguments it never changes
    /// (applying it to too few arguments makes another closure), so there is
    /// one, made the first time it is asked for and kept in a global that the
    /// collector scans as a root. Each mention was an allocation of its own:
    /// two, with the array of its arguments.
    fn plain_closure(&mut self, function: &str) -> IntValue<'ctx> {
        let global = match self.plain_closures.get(function) {
            Some(global) => *global,
            None => {
                let global = self.module.add_global(self.i64_t, None, "plain");
                global.set_linkage(Linkage::Internal);
                global.set_initializer(&self.i64_t.const_zero());
                self.plain_closures.insert(function.to_string(), global);
                global
            }
        };
        let cached = self
            .builder
            .build_load(self.i64_t, global.as_pointer_value(), "cached")
            .unwrap()
            .into_int_value();
        if self.eager_constants {
            return cached;
        }
        let made = self
            .builder
            .build_int_compare(IntPredicate::NE, cached, self.i64_t.const_zero(), "made")
            .unwrap();
        let from = self.builder.get_insert_block().unwrap();
        let make = self.block("make");
        let merge = self.block("plain");
        self.builder.build_conditional_branch(made, merge, make).unwrap();

        self.builder.position_at_end(make);
        let arity = self.arities[function] as u32;
        let fn_ptr = self.functions[function].as_global_value().as_pointer_value();
        let fresh = self.call_val(
            "rt_closure",
            &[
                fn_ptr.into(),
                self.i32c(arity).into(),
                self.i32c(0).into(),
                self.ptr_t.const_null().into(),
            ],
        );
        self.builder.build_store(global.as_pointer_value(), fresh).unwrap();
        self.builder.build_unconditional_branch(merge).unwrap();

        self.builder.position_at_end(merge);
        let phi = self.builder.build_phi(self.i64_t, "closure").unwrap();
        phi.add_incoming(&[(&cached, from), (&fresh, make)]);
        phi.as_basic_value().into_int_value()
    }

    /// Is the value word `w` the Bool `True`? There is one `True`.
    fn is_true(&mut self, w: IntValue<'ctx>) -> IntValue<'ctx> {
        let yes = self.foreign("rt_true_v");
        self.builder
            .build_int_compare(IntPredicate::EQ, w, yes, "true")
            .unwrap()
    }

    /// The condition of an `if`, as an i1. A comparison is worked out as one
    /// and never becomes a Bool value on the way.
    fn gen_cond(&mut self, condition: &Expr) -> Option<IntValue<'ctx>> {
        match condition {
            Expr::Bool(flag) => return Some(self.i1_t.const_int(*flag as u64, false)),
            Expr::Prim { op: op @ (PrimOp::And | PrimOp::Or), args, .. } => {
                return self.either(*op, args);
            }
            Expr::CallBuiltin { symbol, args } if symbol == "rtk$Basics$not" && args.len() == 1 => {
                let flag = self.gen_cond(&args[0])?;
                return Some(self.builder.build_not(flag, "not").unwrap());
            }
            _ => {}
        }
        if let Expr::Prim { op, args, float, int } = condition {
            if matches!(
                op,
                PrimOp::Eq | PrimOp::NotEq | PrimOp::Lt | PrimOp::Le | PrimOp::Gt | PrimOp::Ge
            ) {
                if *float {
                    return self.float_compare(*op, args);
                }
                let sure = args.iter().all(|arg| int_word(arg, &self.steady));
                let a = self.gen(&args[0])?;
                let b = self.gen(&args[1])?;
                if sure {
                    return Some(self.compare_ints(*op, a, b));
                }
                return Some(self.compare(*op, a, b, *int));
            }
        }
        let w = self.gen(condition)?;
        Some(self.is_true(w))
    }

    /// `a && b` or `a || b`, as an i1: the right side is only evaluated when
    /// the left does not already decide it, and neither is made a Bool value
    /// to be asked which Bool it is. (It was: the left side chosen from the
    /// two Bools and then compared with `True`, which the optimizer cannot
    /// undo, not knowing that `True` and `False` are different words.)
    fn either(&mut self, op: PrimOp, args: &[Expr]) -> Option<IntValue<'ctx>> {
        let left = self.gen_cond(&args[0])?;
        let decided = self.builder.get_insert_block().unwrap();
        let right_bb = self.block("right");
        let merge = self.block("either");
        // The left side is done whichever way this goes.
        self.carry_to(right_bb);
        self.carry_to(merge);
        match op {
            PrimOp::And => self.builder.build_conditional_branch(left, right_bb, merge).unwrap(),
            _ => self.builder.build_conditional_branch(left, merge, right_bb).unwrap(),
        };
        self.builder.position_at_end(right_bb);
        let right = self.gen_cond(&args[1]);
        let from_right = self.builder.get_insert_block().unwrap();
        if right.is_some() {
            self.builder.build_unconditional_branch(merge).unwrap();
        }
        self.builder.position_at_end(merge);
        let phi = self.builder.build_phi(self.i1_t, "flag").unwrap();
        // Decided by the left: `False` for `&&`, `True` for `||`.
        let early = self.i1_t.const_int((op == PrimOp::Or) as u64, false);
        phi.add_incoming(&[(&early, decided)]);
        if let Some(right) = right {
            phi.add_incoming(&[(&right, from_right)]);
        }
        Some(phi.as_basic_value().into_int_value())
    }

    /// Are the value words `a` and `b` both Ints (the low bit set in each)?
    fn both_ints(&self, a: IntValue<'ctx>, b: IntValue<'ctx>) -> IntValue<'ctx> {
        let both = self.builder.build_and(a, b, "both").unwrap();
        let low = self
            .builder
            .build_and(both, self.i64_t.const_int(1, false), "low")
            .unwrap();
        self.builder
            .build_int_compare(IntPredicate::NE, low, self.i64_t.const_zero(), "ints")
            .unwrap()
    }

    /// Are the value words `a` and `b` both Floats held in the word (see
    /// `FIMM_SHIFT` in the runtime: the low bit clear, and one of the next two
    /// set)?
    fn both_floats(&self, a: IntValue<'ctx>, b: IntValue<'ctx>) -> IntValue<'ctx> {
        let zero = self.i64_t.const_zero();
        let either = self.builder.build_or(a, b, "either").unwrap();
        let low = self
            .builder
            .build_and(either, self.i64_t.const_int(1, false), "low")
            .unwrap();
        let mut all = self
            .builder
            .build_int_compare(IntPredicate::EQ, low, zero, "no_int")
            .unwrap();
        for word in [a, b] {
            let tag = self
                .builder
                .build_and(word, self.i64_t.const_int(6, false), "tag")
                .unwrap();
            let tagged = self
                .builder
                .build_int_compare(IntPredicate::NE, tag, zero, "tagged")
                .unwrap();
            all = self.builder.build_and(all, tagged, "floats").unwrap();
        }
        all
    }

    /// The double in a Float's value word: rotate the tag back to the top,
    /// take the runtime's constant off the exponent.
    fn float_of_word(&self, w: IntValue<'ctx>) -> FloatValue<'ctx> {
        let high = self
            .builder
            .build_right_shift(w, self.i64_t.const_int(3, false), false, "high")
            .unwrap();
        let low = self
            .builder
            .build_left_shift(w, self.i64_t.const_int(61, false), "low")
            .unwrap();
        let rotated = self.builder.build_or(high, low, "rotated").unwrap();
        let bits = self
            .builder
            .build_int_sub(rotated, self.i64_t.const_int(FIMM_SHIFT, false), "bits")
            .unwrap();
        self.builder
            .build_bit_cast(bits, self.f64_t, "float")
            .unwrap()
            .into_float_value()
    }

    /// The value word a double has if it can be its own word, and whether it
    /// can (an i1).
    fn word_of_float(&self, f: FloatValue<'ctx>) -> (IntValue<'ctx>, IntValue<'ctx>) {
        let zero = self.i64_t.const_zero();
        let bits = self
            .builder
            .build_bit_cast(f, self.i64_t, "bits")
            .unwrap()
            .into_int_value();
        let shifted = self
            .builder
            .build_int_add(bits, self.i64_t.const_int(FIMM_SHIFT, false), "shifted")
            .unwrap();
        let high = self
            .builder
            .build_left_shift(shifted, self.i64_t.const_int(3, false), "high")
            .unwrap();
        let low = self
            .builder
            .build_right_shift(shifted, self.i64_t.const_int(61, false), false, "low")
            .unwrap();
        let word = self.builder.build_or(high, low, "word").unwrap();
        let int_bit = self
            .builder
            .build_and(word, self.i64_t.const_int(1, false), "int_bit")
            .unwrap();
        let not_int = self
            .builder
            .build_int_compare(IntPredicate::EQ, int_bit, zero, "not_int")
            .unwrap();
        let tag = self
            .builder
            .build_and(word, self.i64_t.const_int(6, false), "tag")
            .unwrap();
        let tagged = self
            .builder
            .build_int_compare(IntPredicate::NE, tag, zero, "tagged")
            .unwrap();
        let fits = self.builder.build_and(not_int, tagged, "fits").unwrap();
        (word, fits)
    }

    /// What is `at` bytes into the object the value word `of` points to.
    /// Go to `then` if `flag` and to `otherwise` if not; with `nearly_always`,
    /// said to be `then` nearly every time. That is said where the other way
    /// is the long way round (a call of the runtime for operands the type
    /// checker has said are not what they would have to be for it): the
    /// optimizer then lays the short way out in a line, and keeps what it
    /// holds in registers the long way's call would have to save.
    fn branch(
        &self,
        flag: IntValue<'ctx>,
        then: inkwell::basic_block::BasicBlock<'ctx>,
        otherwise: inkwell::basic_block::BasicBlock<'ctx>,
        nearly_always: bool,
    ) {
        let branch = self.builder.build_conditional_branch(flag, then, otherwise).unwrap();
        if nearly_always {
            let weights = self.ctx.metadata_node(&[
                self.ctx.metadata_string("branch_weights").into(),
                self.i32_t.const_int(1 << 20, false).into(),
                self.i32_t.const_int(1, false).into(),
            ]);
            branch.set_metadata(weights, self.ctx.get_kind_id("prof")).unwrap();
        }
    }

    /// The chunk a cursor over the list `xs` is in: `xs`, unless it is a
    /// chunk with nothing in it, which is rare enough to ask the runtime
    /// about. (The count read where `xs` is the empty list is whatever is
    /// there in the value that is the empty list, and is not used.)
    fn cursor_chunk(&mut self, xs: IntValue<'ctx>) -> IntValue<'ctx> {
        let i8_t = self.ctx.i8_type();
        let tag = self.load_at(xs, 0, i8_t, "tag");
        let len = self.load_at(xs, LIST_LEN_AT, self.i32_t, "len");
        let is_chunk = self
            .builder
            .build_int_compare(IntPredicate::EQ, tag, i8_t.const_int(LIST_TAG, false), "chunk")
            .unwrap();
        let none = self
            .builder
            .build_int_compare(IntPredicate::EQ, len, self.i32_t.const_zero(), "none")
            .unwrap();
        let empty = self.builder.build_and(is_chunk, none, "empty").unwrap();
        let from = self.builder.get_insert_block().unwrap();
        let skip = self.block("skip");
        let done = self.block("in");
        let not_empty = self.builder.build_not(empty, "some").unwrap();
        self.branch(not_empty, done, skip, true);
        self.builder.position_at_end(skip);
        let norm = self.builtin_fn("rt_cur_norm", 1);
        let skipped = self
            .builder
            .build_call(norm, &[xs.into()], "n")
            .unwrap()
            .try_as_basic_value()
            .left()
            .unwrap()
            .into_int_value();
        self.builder.build_unconditional_branch(done).unwrap();
        self.builder.position_at_end(done);
        let phi = self.builder.build_phi(self.i64_t, "chunk").unwrap();
        phi.add_incoming(&[(&xs, from), (&skipped, skip)]);
        phi.as_basic_value().into_int_value()
    }

    /// The address of the first element of the chunk `n`, or with `end` the
    /// address its elements end at. 0 where `n` is the empty list.
    fn cursor_bound(&mut self, n: IntValue<'ctx>, end: bool) -> IntValue<'ctx> {
        let i8_t = self.ctx.i8_type();
        let tag = self.load_at(n, 0, i8_t, "tag");
        let is_chunk = self
            .builder
            .build_int_compare(IntPredicate::EQ, tag, i8_t.const_int(LIST_TAG, false), "chunk")
            .unwrap();
        let from = self.builder.get_insert_block().unwrap();
        let look = self.block("items");
        let done = self.block("bound");
        self.builder.build_conditional_branch(is_chunk, look, done).unwrap();
        self.builder.position_at_end(look);
        let data = self.load_at(n, LIST_DATA_AT, self.i64_t, "data");
        let items = self.load_at(data, LBACK_ITEMS_AT, self.i64_t, "elements");
        let mut index = self.load_at(n, LIST_OFF_AT, self.i32_t, "off");
        if end {
            let len = self.load_at(n, LIST_LEN_AT, self.i32_t, "len");
            index = self.builder.build_int_add(index, len, "end").unwrap();
        }
        let index = self.builder.build_int_z_extend(index, self.i64_t, "index").unwrap();
        let bytes = self.builder.build_left_shift(index, self.i64_t.const_int(3, false), "bytes").unwrap();
        let address = self.builder.build_int_add(items, bytes, "address").unwrap();
        self.builder.build_unconditional_branch(done).unwrap();
        self.builder.position_at_end(done);
        let phi = self.builder.build_phi(self.i64_t, "bound").unwrap();
        phi.add_incoming(&[(&self.i64_t.const_zero(), from), (&address, look)]);
        phi.as_basic_value().into_int_value()
    }

    /// The function `function` with `caps` as the first of its arguments: a
    /// closure that takes the rest.
    fn closure_of(&mut self, function: &str, caps: &[IntValue<'ctx>]) -> IntValue<'ctx> {
        let arity = self.arities[function] as u32;
        let fn_ptr = self.functions[function].as_global_value().as_pointer_value();
        match caps[..] {
            [a] if arity >= 1 => {
                return self.call_val(
                    "rt_closure1",
                    &[fn_ptr.into(), self.i32c(arity).into(), a.into()],
                )
            }
            [a, b] if arity >= 2 => {
                return self.call_val(
                    "rt_closure2",
                    &[fn_ptr.into(), self.i32c(arity).into(), a.into(), b.into()],
                )
            }
            _ => {}
        }
        let array = self.value_array(caps);
        self.call_val(
            "rt_closure",
            &[
                fn_ptr.into(),
                self.i32c(arity).into(),
                self.i32c(caps.len() as u32).into(),
                array.into(),
            ],
        )
    }

    /// `f` applied to `args`, `f` a function value. Where it is a function
    /// nothing has been applied to and these are all the arguments it takes
    /// (a function passed by name, a lambda that captures nothing, a kernel
    /// function), it is called here, as a function named in the call would
    /// be. Anything else is the runtime's to apply: it has what was captured
    /// to put before the arguments, or a closure to make of too few, or a
    /// result to apply the rest of too many to.
    fn apply(&mut self, f: IntValue<'ctx>, args: &[IntValue<'ctx>]) -> IntValue<'ctx> {
        let through_runtime = |this: &Self| match args {
            [a] => this.call_val("rt_apply1", &[f.into(), (*a).into()]),
            [a, b] => this.call_val("rt_apply2", &[f.into(), (*a).into(), (*b).into()]),
            [a, b, c] => {
                this.call_val("rt_apply3", &[f.into(), (*a).into(), (*b).into(), (*c).into()])
            }
            _ => {
                let array = this.value_array(args);
                this.call_val(
                    "rt_apply",
                    &[f.into(), this.i32c(args.len() as u32).into(), array.into()],
                )
            }
        };
        if args.is_empty() || args.len() > 4 || !self.inline_apply {
            return through_runtime(self);
        }
        // Looking at what the function value is, calling it one way or the
        // other and taking the answer of either is a dozen instructions in
        // four blocks, and a program that draws charts called a function
        // value in a thousand places: so it is a function of this module's
        // own, `alm.apply<n>`, and where it would have been is a call. The
        // function ends in the call it makes, which is then a jump, so what
        // a call through it costs over one made in place is the jump there.
        if self.use_helpers && !self.helping && args.len() <= 3 {
            let helper = self.apply_helper(args.len());
            let mut all: Vec<BasicMetadataValueEnum> = vec![f.into()];
            all.extend(args.iter().map(|a| BasicMetadataValueEnum::from(*a)));
            let call = self.builder.build_call(helper, &all, "applied").unwrap();
            return call.try_as_basic_value().left().unwrap().into_int_value();
        }
        let look = self.block("closure");
        let direct = self.block("direct");
        let slow = self.block("applied");
        let done = self.block("called");
        let low = self.builder.build_and(f, self.i64_t.const_int(7, false), "low").unwrap();
        let pointer = self
            .builder
            .build_int_compare(IntPredicate::EQ, low, self.i64_t.const_zero(), "pointer")
            .unwrap();
        self.builder.build_conditional_branch(pointer, look, slow).unwrap();

        self.builder.position_at_end(look);
        let i8_t = self.ctx.i8_type();
        let tag = self.load_at(f, 0, i8_t, "tag");
        let counts = self.load_at(f, CLOSURE_COUNTS_AT, self.i64_t, "counts");
        let is_closure = self
            .builder
            .build_int_compare(IntPredicate::EQ, tag, i8_t.const_int(CLOSURE_TAG, false), "is")
            .unwrap();
        let takes_these = self
            .builder
            .build_int_compare(
                IntPredicate::EQ,
                counts,
                self.i64_t.const_int(args.len() as u64, false),
                "takes",
            )
            .unwrap();
        let both = self.builder.build_and(is_closure, takes_these, "both").unwrap();
        self.builder.build_conditional_branch(both, direct, slow).unwrap();

        self.builder.position_at_end(direct);
        let func = self.load_at(f, CLOSURE_FUNC_AT, self.i64_t, "func");
        let func = self.builder.build_int_to_ptr(func, self.ptr_t, "function").unwrap();
        let params: Vec<inkwell::types::BasicMetadataTypeEnum> =
            args.iter().map(|_| self.i64_t.into()).collect();
        let fn_type = self.i64_t.fn_type(&params, false);
        let metas: Vec<BasicMetadataValueEnum> = args.iter().map(|a| (*a).into()).collect();
        let called = self
            .builder
            .build_indirect_call(fn_type, func, &metas, "c")
            .unwrap()
            .try_as_basic_value()
            .left()
            .unwrap()
            .into_int_value();
        let direct_end = self.builder.get_insert_block().unwrap();
        self.builder.build_unconditional_branch(done).unwrap();

        self.builder.position_at_end(slow);
        let applied = through_runtime(self);
        let slow_end = self.builder.get_insert_block().unwrap();
        self.builder.build_unconditional_branch(done).unwrap();

        self.builder.position_at_end(done);
        let phi = self.builder.build_phi(self.i64_t, "result").unwrap();
        phi.add_incoming(&[(&called, direct_end), (&applied, slow_end)]);
        phi.as_basic_value().into_int_value()
    }

    /// `alm.apply<n>`: `apply` for a function value and `n` arguments, as a
    /// function. It is never put in place where it is called.
    fn apply_helper(&mut self, n: usize) -> FunctionValue<'ctx> {
        let name = ["alm.apply1", "alm.apply2", "alm.apply3"][n - 1];
        if let Some(&function) = self.helpers.get(name) {
            return function;
        }
        let params = vec![self.i64_t.into(); n + 1];
        let function =
            self.module.add_function(name, self.i64_t.fn_type(&params, false), Some(Linkage::Internal));
        let kind = inkwell::attributes::Attribute::get_named_enum_kind_id("noinline");
        function.add_attribute(AttributeLoc::Function, self.ctx.create_enum_attribute(kind, 0));
        let aside = self.aside(function);
        let given: Vec<IntValue<'ctx>> = function.get_param_iter().map(|param| param.into_int_value()).collect();
        let result = self.apply(given[0], &given[1..]);
        self.builder.build_return(Some(&result)).unwrap();
        self.back(aside);
        self.helpers.insert(name, function);
        function
    }

    /// Start writing `helper`, a function of the generator's own, in the
    /// middle of writing another: what is being written, where, and what is
    /// known there are put aside, for `back` to return to.
    fn aside(&mut self, helper: FunctionValue<'ctx>) -> Aside<'ctx> {
        let aside = Aside {
            at: self.builder.get_insert_block(),
            function: self.cur_fn.replace(helper),
            known: std::mem::take(&mut self.known),
            known_in: self.known_in.take(),
        };
        self.helping = true;
        let entry = self.ctx.append_basic_block(helper, "entry");
        self.builder.position_at_end(entry);
        aside
    }

    fn back(&mut self, aside: Aside<'ctx>) {
        self.helping = false;
        self.cur_fn = aside.function;
        (self.known, self.known_in) = (aside.known, aside.known_in);
        if let Some(at) = aside.at {
            self.builder.position_at_end(at);
        }
    }

    fn load_at(
        &self,
        of: IntValue<'ctx>,
        at: u64,
        tipe: inkwell::types::IntType<'ctx>,
        name: &str,
    ) -> IntValue<'ctx> {
        let slot = self.address(of, at);
        self.builder.build_load(tipe, slot, name).unwrap().into_int_value()
    }

    /// The address `at` bytes into the object `of`: so many bytes from the
    /// pointer the word is, and said that way. The optimizer then knows two
    /// places in one object apart, so that what was stored in one or read
    /// from it is still known after a store to another; the sum of the word
    /// and the offset made into a pointer told it nothing, and a field just
    /// written was read back, and a record asked its shape before each of
    /// three reads in a row.
    fn address(&self, of: IntValue<'ctx>, at: u64) -> PointerValue<'ctx> {
        let object = self.builder.build_int_to_ptr(of, self.ptr_t, "object").unwrap();
        if at == 0 {
            return object;
        }
        unsafe {
            self.builder
                .build_in_bounds_gep(self.ctx.i8_type(), object, &[self.i64_t.const_int(at, false)], "slot")
                .unwrap()
        }
    }

    fn store_at(&self, of: IntValue<'ctx>, at: u64, value: inkwell::values::BasicValueEnum<'ctx>) {
        let slot = self.address(of, at);
        self.builder.build_store(slot, value).unwrap();
    }

    fn load_ptr_at(&self, of: IntValue<'ctx>, at: u64, name: &str) -> PointerValue<'ctx> {
        let slot = self.address(of, at);
        self.builder.build_load(self.ptr_t, slot, name).unwrap().into_pointer_value()
    }

    /// A new record of `fields` fields of the shape `shape`, the values of
    /// its fields yet to be written: its number and, four bytes in, how many
    /// fields it has, and the names. The allocator is told the size of what
    /// the record uses, not of the room it has: see the runtime's
    /// `record_alloc`, which this is.
    fn record(&mut self, fields: usize, shape: PointerValue<'ctx>) -> IntValue<'ctx> {
        let record = self.alloc(record_size(fields), RECORD_VALUES_AT + 8 * fields as u64);
        let header = self.i64_t.const_int(RECORD_TAG | (fields as u64) << 32, false);
        self.store_at(record, 0, header.into());
        self.store_at(record, RECORD_NAMES_AT, shape.into());
        record
    }

    /// The names of the fields of a record, in order: the one array of them
    /// for the shape, which is how a record says what shape it is.
    fn shape(&mut self, names: &[&str]) -> PointerValue<'ctx> {
        let key: Vec<String> = names.iter().map(|name| name.to_string()).collect();
        if let Some(shape) = self.shapes.get(&key) {
            return *shape;
        }
        // Never an array of none: a record of no fields has names too, to
        // point at.
        let mut pointers: Vec<PointerValue<'ctx>> = names.iter().map(|name| self.field_name(name)).collect();
        if pointers.is_empty() {
            pointers.push(self.ptr_t.const_null());
        }
        let array = self.ptr_t.const_array(&pointers);
        // The array is the shape: every object of the program that mentions
        // the shape has to mean the same one. Each defines it, by a name
        // that says which it is, and the linker keeps one of those.
        let global = if self.shared {
            let global = self.module.add_global(array.get_type(), None, &format!("alm.shape.{}", names.join(".")));
            global.set_linkage(Linkage::LinkOnceODR);
            global.set_visibility(inkwell::GlobalVisibility::Hidden);
            global
        } else {
            let global = self.module.add_global(array.get_type(), None, "shape");
            global.set_linkage(Linkage::Internal);
            global
        };
        global.set_constant(true);
        global.set_initializer(&array);
        let shape = global.as_pointer_value();
        self.shapes.insert(key, shape);
        shape
    }

    /// Room for an object of `room` bytes, a multiple of 8, of which it uses
    /// the first `used`, which is what the collector will read of it: the
    /// runtime's `immix_alloc_as`, here. Where there is room in the current
    /// block, which is nearly every time, that is a dozen instructions and no
    /// call: the size in the word before the object, a bit set to say an
    /// object starts there, and the block's cursor moved past it. Every word
    /// of the `used` is the caller's to write, before anything else is
    /// allocated.
    fn alloc(&mut self, room: u64, used: u64) -> IntValue<'ctx> {
        debug_assert!(room % 8 == 0 && used <= room);
        let function = match self.alloc_fn {
            Some(function) => function,
            None => {
                let function = self.emit_alloc();
                self.alloc_fn = Some(function);
                function
            }
        };
        let (room, used) = (self.i64_t.const_int(room, false), self.i64_t.const_int(used, false));
        self.builder
            .build_call(function, &[room.into(), used.into()], "new")
            .unwrap()
            .try_as_basic_value()
            .left()
            .unwrap()
            .into_int_value()
    }

    /// `alm.alloc`: see `alloc`. The runtime's `AlmHeap` is five words, of
    /// which this reads the cursor, the end of the block, the bits that say
    /// where objects start, and where the heap begins.
    fn emit_alloc(&mut self) -> FunctionValue<'ctx> {
        let heap_type = self.i64_t.array_type(5);
        let heap = self.module.add_global(heap_type, None, "ALM_HEAP").as_pointer_value();
        let slow_fn = self.module.add_function(
            "rt_alloc_slow",
            self.i64_t.fn_type(&[self.i64_t.into()], false),
            Some(Linkage::External),
        );
        let function = self.module.add_function(
            "alm.alloc",
            self.i64_t.fn_type(&[self.i64_t.into(), self.i64_t.into()], false),
            Some(Linkage::Internal),
        );
        let b = self.ctx.create_builder();
        let entry = self.ctx.append_basic_block(function, "entry");
        let fast = self.ctx.append_basic_block(function, "room");
        let slow = self.ctx.append_basic_block(function, "none");
        b.position_at_end(entry);
        let room = function.get_nth_param(0).unwrap().into_int_value();
        let used = function.get_nth_param(1).unwrap().into_int_value();
        let word = |b: &Builder<'ctx>, i: u64, name: &str| unsafe {
            b.build_in_bounds_gep(
                heap_type,
                heap,
                &[self.i64_t.const_zero(), self.i64_t.const_int(i, false)],
                name,
            )
            .unwrap()
        };
        let (cur_at, end_at) = (word(&b, 0, "cur_at"), word(&b, 1, "end_at"));
        let (bits_at, base_at) = (word(&b, 3, "bits_at"), word(&b, 4, "base_at"));
        let eight = self.i64_t.const_int(8, false);
        let cur = b.build_load(self.i64_t, cur_at, "cur").unwrap().into_int_value();
        let object = b.build_int_add(cur, eight, "object").unwrap();
        let next = b.build_int_add(object, room, "next").unwrap();
        let end = b.build_load(self.i64_t, end_at, "end").unwrap().into_int_value();
        let fits = b.build_int_compare(IntPredicate::ULE, next, end, "fits").unwrap();
        let branch = b.build_conditional_branch(fits, fast, slow).unwrap();
        let weights = self.ctx.metadata_node(&[
            self.ctx.metadata_string("branch_weights").into(),
            self.i32_t.const_int(1 << 20, false).into(),
            self.i32_t.const_int(1, false).into(),
        ]);
        branch.set_metadata(weights, self.ctx.get_kind_id("prof")).unwrap();

        b.position_at_end(fast);
        // The size, in the word before the object.
        let header = b.build_int_to_ptr(cur, self.ptr_t, "header").unwrap();
        b.build_store(header, used).unwrap();
        // An object starts here: one bit for each eight bytes of the heap.
        let base = b.build_load(self.i64_t, base_at, "base").unwrap().into_int_value();
        let bits = b.build_load(self.i64_t, bits_at, "bits").unwrap().into_int_value();
        let from_base = b.build_int_sub(object, base, "from_base").unwrap();
        let granule = b.build_right_shift(from_base, self.i64_t.const_int(3, false), false, "granule").unwrap();
        let byte = b.build_right_shift(granule, self.i64_t.const_int(3, false), false, "byte").unwrap();
        let byte_at = b.build_int_add(bits, byte, "byte_at").unwrap();
        let byte_at = b.build_int_to_ptr(byte_at, self.ptr_t, "byte_slot").unwrap();
        let i8_t = self.ctx.i8_type();
        let old = b.build_load(i8_t, byte_at, "old").unwrap().into_int_value();
        let which = b.build_and(granule, self.i64_t.const_int(7, false), "which").unwrap();
        let which = b.build_int_truncate(which, i8_t, "which8").unwrap();
        let bit = b.build_left_shift(i8_t.const_int(1, false), which, "bit").unwrap();
        b.build_store(byte_at, b.build_or(old, bit, "set").unwrap()).unwrap();
        b.build_store(cur_at, next).unwrap();
        b.build_return(Some(&object)).unwrap();

        b.position_at_end(slow);
        let call = b.build_call(slow_fn, &[room.into()], "made").unwrap();
        let made = call.try_as_basic_value().left().unwrap().into_int_value();
        let header = b.build_int_sub(made, eight, "header_at").unwrap();
        let header = b.build_int_to_ptr(header, self.ptr_t, "header").unwrap();
        b.build_store(header, used).unwrap();
        b.build_return(Some(&made)).unwrap();
        function
    }

    /// The function that stands for one of the sequences generated code is
    /// full of, written the first time it is wanted: `alm.late.number` and
    /// `alm.late.number.int` for `number_of`, `alm.late.float` for
    /// `float_word`. A program calls it where it would have had the sequence,
    /// and has the sequence there in the end all the same: an optimized build
    /// puts each call's function in its place once the optimizer is done
    /// (see `optimize` for what that saves), and only a `--dev` build, which
    /// is asked for to be quick to make, leaves the calls.
    fn helper(&mut self, name: &'static str) -> FunctionValue<'ctx> {
        if let Some(&function) = self.helpers.get(name) {
            return function;
        }
        let reads = name != "alm.late.float";
        let fn_type = match reads {
            true => self.f64_t.fn_type(&[self.i64_t.into()], false),
            false => self.i64_t.fn_type(&[self.f64_t.into()], false),
        };
        let function = self.module.add_function(name, fn_type, Some(Linkage::Internal));
        let attribute = |name: &str, value: u64| {
            self.ctx.create_enum_attribute(inkwell::attributes::Attribute::get_named_enum_kind_id(name), value)
        };
        function.add_attribute(AttributeLoc::Function, attribute("noinline", 0));
        function.add_attribute(AttributeLoc::Function, attribute("nounwind", 0));
        if reads {
            // What a Float's word stands for is the word's alone to say: a
            // Float that was allocated is never changed, and is there for as
            // long as its word is held. So the optimizer is told that this
            // reads nothing (`memory(none)`), and two readings of one word
            // are one whatever was called or written between them: a
            // quarter of the readings in a geometry library. (It is not told
            // the same of `alm.late.float`, which may allocate: what the
            // allocator keeps count in would be taken not to have changed.)
            // `ALM_NO_PURE_DECODE` says only that nothing is written.
            let memory = if std::env::var_os("ALM_NO_PURE_DECODE").is_some() { 0b01_01_01 } else { 0 };
            function.add_attribute(AttributeLoc::Function, attribute("memory", memory));
            function.add_attribute(AttributeLoc::Function, attribute("willreturn", 0));
        }
        // Its body is written by what writes the sequence in place, with the
        // function being generated, and what is known in it, put aside.
        let aside = self.aside(function);
        let argument = function.get_nth_param(0).unwrap();
        match name {
            "alm.late.float" => {
                let word = self.float_word(argument.into_float_value());
                self.builder.build_return(Some(&word)).unwrap();
            }
            _ => {
                let double = self.number_of(argument.into_int_value(), name == "alm.late.number.int");
                self.builder.build_return(Some(&double)).unwrap();
            }
        }
        self.back(aside);
        self.helpers.insert(name, function);
        function
    }

    fn call_helper(
        &self,
        helper: FunctionValue<'ctx>,
        argument: BasicMetadataValueEnum<'ctx>,
    ) -> inkwell::values::BasicValueEnum<'ctx> {
        self.builder.build_call(helper, &[argument], "h").unwrap().try_as_basic_value().left().unwrap()
    }

    /// The value word of a double: the double itself, rotated, for nearly
    /// every one, and an allocation for the rest (see `word_of_float`).
    fn float_word(&mut self, double: FloatValue<'ctx>) -> IntValue<'ctx> {
        if self.use_helpers && !self.helping {
            let helper = self.helper("alm.late.float");
            return self.call_helper(helper, double.into()).into_int_value();
        }
        let boxed = self.block("boxed");
        let merge = self.block("float");
        self.carry_to(merge);
        let (word, fits) = self.word_of_float(double);
        let from = self.builder.get_insert_block().unwrap();
        self.branch(fits, merge, boxed, true);

        self.builder.position_at_end(boxed);
        let allocated = self.call_val("rt_float", &[double.into()]);
        self.builder.build_unconditional_branch(merge).unwrap();

        self.builder.position_at_end(merge);
        let phi = self.builder.build_phi(self.i64_t, "float").unwrap();
        phi.add_incoming(&[(&word, from), (&allocated, boxed)]);
        phi.as_basic_value().into_int_value()
    }

    /// The double a number's value word stands for: a Float that is its own
    /// word, an Int (a `Float` written without a point is held as one), or a
    /// Float the runtime allocated.
    fn number(&mut self, w: IntValue<'ctx>) -> FloatValue<'ctx> {
        self.number_of(w, false)
    }

    /// `number`, of a word that is `likely_int` an Int (the argument of
    /// `toFloat`) or likely a Float that is its own word.
    fn number_of(&mut self, w: IntValue<'ctx>, likely_int: bool) -> FloatValue<'ctx> {
        if self.use_helpers && !self.helping {
            let helper = self.helper(if likely_int { "alm.late.number.int" } else { "alm.late.number" });
            return self.call_helper(helper, w.into()).into_float_value();
        }
        // The one case that is expected is done here, a Float that is its
        // own word or (for `toFloat`) an Int; the runtime answers for the
        // others. (Both cases and a call for the third, at every reading of
        // a Float, were two blocks in five of all that a geometry library
        // compiled to.)
        let zero = self.i64_t.const_zero();
        let slow = self.block("other_number");
        let merge = self.block("double");
        self.carry_to(merge);

        let int_bit = self.builder.build_and(w, self.i64_t.const_int(1, false), "int_bit").unwrap();
        let is_int = self.builder.build_int_compare(IntPredicate::NE, int_bit, zero, "is_int").unwrap();
        let expected = if likely_int {
            is_int
        } else {
            let tag = self.builder.build_and(w, self.i64_t.const_int(7, false), "tag").unwrap();
            let tagged = self.builder.build_int_compare(IntPredicate::NE, tag, zero, "tagged").unwrap();
            let not_int = self.builder.build_not(is_int, "not_int").unwrap();
            self.builder.build_and(tagged, not_int, "in_word").unwrap()
        };
        // What the word is if it is what is expected is worked out before
        // it is known to be: it is arithmetic on the word, whatever the word,
        // and a block of its own for it is a block more for the code
        // generator, which takes longer over a block than over what is in it.
        let direct = if likely_int {
            let n = self.builder.build_right_shift(w, self.i64_t.const_int(1, false), true, "n").unwrap();
            self.builder.build_signed_int_to_float(n, self.f64_t, "of_int").unwrap()
        } else {
            self.float_of_word(w)
        };
        let direct_bb = self.builder.get_insert_block().unwrap();
        self.branch(expected, merge, slow, true);

        self.builder.position_at_end(slow);
        let loaded = self
            .builder
            .build_call(self.runtime["rt_num"], &[w.into()], "num")
            .unwrap()
            .try_as_basic_value()
            .left()
            .unwrap()
            .into_float_value();
        self.builder.build_unconditional_branch(merge).unwrap();

        self.builder.position_at_end(merge);
        let phi = self.builder.build_phi(self.f64_t, "double").unwrap();
        phi.add_incoming(&[(&direct, direct_bb), (&loaded, slow)]);
        phi.as_basic_value().into_float_value()
    }

    /// An expression that is a `Float`, as a double. Arithmetic the checker
    /// typed as Float (`Expr::Prim::float`) is done on doubles all the way
    /// down, with no value word for what is in between; a local held as a
    /// double is that double; anything else is evaluated to its value word
    /// and read (`number`).
    fn float_expr(&mut self, expr: &Expr) -> Option<FloatValue<'ctx>> {
        match expr {
            Expr::Float(f) => Some(self.f64_t.const_float(*f)),
            Expr::Int(n) => Some(self.f64_t.const_float(*n as f64)),
            Expr::Local(name) => match self.locals[name] {
                Binding::Float(double) | Binding::Both(_, double) => Some(double),
                Binding::FloatSlot(slot) => Some(
                    self.builder.build_load(self.f64_t, slot, name).unwrap().into_float_value(),
                ),
                Binding::Reg(_) | Binding::Slot(_) => {
                    let word = self.gen(expr)?;
                    Some(self.number(word))
                }
            },
            Expr::Prim { op, args, float: true, .. } if is_float_arithmetic(expr) => {
                self.float_arithmetic(*op, args)
            }
            // `toFloat n`: the Int, as a double.
            Expr::CallBuiltin { symbol, args } if symbol == "rtk$Basics$toFloat" && args.len() == 1 => {
                let sure = int_word(&args[0], &self.steady);
                let word = self.gen(&args[0])?;
                if sure {
                    let one = self.i64_t.const_int(1, false);
                    let n = self.builder.build_right_shift(word, one, true, "n").unwrap();
                    return Some(self.builder.build_signed_int_to_float(n, self.f64_t, "of_int").unwrap());
                }
                Some(self.number_of(word, true))
            }
            _ => {
                let word = self.gen(expr)?;
                Some(self.number(word))
            }
        }
    }

    /// `a + b`, `a - b`, `a * b`, `a / b` or `-a` of Floats, as a double.
    fn float_arithmetic(&mut self, op: PrimOp, args: &[Expr]) -> Option<FloatValue<'ctx>> {
        let a = self.float_expr(&args[0])?;
        let b = match op {
            PrimOp::Neg => None,
            _ => Some(self.float_expr(&args[1])?),
        };
        Some(self.float_op(op, a, b))
    }

    /// One operation of Float arithmetic, on doubles: `-a` with no `b`.
    fn float_op(&self, op: PrimOp, a: FloatValue<'ctx>, b: Option<FloatValue<'ctx>>) -> FloatValue<'ctx> {
        let Some(b) = b else {
            return self.builder.build_float_neg(a, "fneg").unwrap();
        };
        match op {
            PrimOp::Add => self.builder.build_float_add(a, b, "fadd").unwrap(),
            PrimOp::Sub => self.builder.build_float_sub(a, b, "fsub").unwrap(),
            PrimOp::Mul => self.builder.build_float_mul(a, b, "fmul").unwrap(),
            _ => self.builder.build_float_div(a, b, "fdiv").unwrap(),
        }
    }

    /// A comparison of two Floats, as an i1.
    fn float_compare(&mut self, op: PrimOp, args: &[Expr]) -> Option<IntValue<'ctx>> {
        let predicate = match op {
            PrimOp::Eq => FloatPredicate::OEQ,
            PrimOp::NotEq => FloatPredicate::UNE,
            PrimOp::Lt => FloatPredicate::OLT,
            PrimOp::Le => FloatPredicate::OLE,
            PrimOp::Gt => FloatPredicate::OGT,
            _ => FloatPredicate::OGE,
        };
        let a = self.float_expr(&args[0])?;
        let b = self.float_expr(&args[1])?;
        Some(self.builder.build_float_compare(predicate, a, b, "of_floats").unwrap())
    }

    /// `a op b` for a comparison, as an i1: two Ints compare as their words
    /// do (the tag bit is the same in both), two Floats as doubles, anything
    /// else in the runtime.
    /// A comparison of two value words that are Ints: of the words, which
    /// are in the order the Ints are.
    fn compare_ints(&self, op: PrimOp, a: IntValue<'ctx>, b: IntValue<'ctx>) -> IntValue<'ctx> {
        let predicate = match op {
            PrimOp::Eq => IntPredicate::EQ,
            PrimOp::NotEq => IntPredicate::NE,
            PrimOp::Lt => IntPredicate::SLT,
            PrimOp::Le => IntPredicate::SLE,
            PrimOp::Gt => IntPredicate::SGT,
            _ => IntPredicate::SGE,
        };
        self.builder.build_int_compare(predicate, a, b, "of_ints").unwrap()
    }

    /// `a + b`, `a - b` or `a * b` of two value words that are Ints: an Int
    /// `n` is the word `2n + 1`, and overflow wraps as the runtime's does.
    fn int_arith(&self, op: PrimOp, a: IntValue<'ctx>, b: IntValue<'ctx>) -> IntValue<'ctx> {
        let one = self.i64_t.const_int(1, false);
        match op {
            // (2x + 1) + (2y + 1) - 1
            PrimOp::Add => {
                let sum = self.builder.build_int_add(a, b, "sum").unwrap();
                self.builder.build_int_sub(sum, one, "add").unwrap()
            }
            // (2x + 1) - (2y + 1) + 1
            PrimOp::Sub => {
                let difference = self.builder.build_int_sub(a, b, "difference").unwrap();
                self.builder.build_int_add(difference, one, "sub").unwrap()
            }
            // x * 2y + 1
            _ => {
                let x = self.builder.build_right_shift(a, one, true, "x").unwrap();
                let twice_y = self.builder.build_int_sub(b, one, "twice_y").unwrap();
                let product = self.builder.build_int_mul(x, twice_y, "product").unwrap();
                self.builder.build_int_add(product, one, "mul").unwrap()
            }
        }
    }

    /// Whether `name` is wanted as a double somewhere in `expr`: it is an
    /// operand of Float arithmetic or of a comparison of Floats, it is
    /// handed to a function that takes that argument as a double, or it is
    /// what a parameter of this loop held as a double is next time round.
    fn wanted_as_double(&self, expr: &Expr, name: &str) -> bool {
        let is = |arg: &Expr| matches!(arg, Expr::Local(local) if local == name);
        let wanted = match expr {
            Expr::Prim { args, float: true, .. } => args.iter().any(is),
            Expr::CallDirect { function, args } => match self.workers.get(function) {
                Some((_, doubles)) => args.iter().zip(doubles).any(|(arg, double)| *double && is(arg)),
                None => false,
            },
            Expr::TailCall { args } => {
                args.iter().zip(&self.slots).any(|(arg, (_, double))| *double && is(arg))
            }
            _ => false,
        };
        wanted || expr.children().into_iter().any(|child| self.wanted_as_double(child, name))
    }

    fn compare(&mut self, op: PrimOp, a: IntValue<'ctx>, b: IntValue<'ctx>, int: bool) -> IntValue<'ctx> {
        let (predicate, float_predicate, name) = match op {
            PrimOp::Eq => (IntPredicate::EQ, FloatPredicate::OEQ, "rt_eq"),
            PrimOp::NotEq => (IntPredicate::NE, FloatPredicate::UNE, "rt_neq"),
            PrimOp::Lt => (IntPredicate::SLT, FloatPredicate::OLT, "rt_lt"),
            PrimOp::Le => (IntPredicate::SLE, FloatPredicate::OLE, "rt_le"),
            PrimOp::Gt => (IntPredicate::SGT, FloatPredicate::OGT, "rt_gt"),
            _ => (IntPredicate::SGE, FloatPredicate::OGE, "rt_ge"),
        };
        let ints = self.both_ints(a, b);
        let fast = self.block("cmp_ints");
        let other = self.block("cmp_other");
        let floats_bb = self.block("cmp_floats");
        let slow = self.block("cmp_any");
        let merge = self.block("cmp");
        self.carry_to(merge);
        self.branch(ints, fast, other, int);

        self.builder.position_at_end(fast);
        let quick = self.builder.build_int_compare(predicate, a, b, "quick").unwrap();
        self.builder.build_unconditional_branch(merge).unwrap();

        self.builder.position_at_end(other);
        let floats = self.both_floats(a, b);
        self.builder.build_conditional_branch(floats, floats_bb, slow).unwrap();

        self.builder.position_at_end(floats_bb);
        let (x, y) = (self.float_of_word(a), self.float_of_word(b));
        let of_floats = self
            .builder
            .build_float_compare(float_predicate, x, y, "of_floats")
            .unwrap();
        self.builder.build_unconditional_branch(merge).unwrap();

        self.builder.position_at_end(slow);
        let word = self.call_val(name, &[a.into(), b.into()]);
        let general = self.is_true(word);
        self.builder.build_unconditional_branch(merge).unwrap();

        self.builder.position_at_end(merge);
        let phi = self.builder.build_phi(self.i1_t, "flag").unwrap();
        phi.add_incoming(&[(&quick, fast), (&of_floats, floats_bb), (&general, slow)]);
        phi.as_basic_value().into_int_value()
    }

    /// `a + b`, `a - b`, `a * b` or `a / b`: two Ints here, on their words (an
    /// Int `n` is the word `2n + 1`, and overflow wraps as the runtime's
    /// does); two Floats here, as doubles; anything else in the runtime. `/`
    /// has no case for Ints: its answer is a Float.
    fn arith(&mut self, op: PrimOp, a: IntValue<'ctx>, b: IntValue<'ctx>, int: bool) -> IntValue<'ctx> {
        let name = match op {
            PrimOp::Add => "rt_add",
            PrimOp::Sub => "rt_sub",
            PrimOp::Mul => "rt_mul",
            _ => "rt_fdiv",
        };
        let other = self.block("not_ints");
        let floats_bb = self.block("floats");
        let boxed = self.block("boxed");
        let slow = self.block("numbers");
        let merge = self.block("arith");
        self.carry_to(merge);
        let mut incoming: Vec<(IntValue<'ctx>, inkwell::basic_block::BasicBlock<'ctx>)> = Vec::new();

        if op == PrimOp::FDiv {
            self.builder.build_unconditional_branch(other).unwrap();
        } else {
            let ints = self.both_ints(a, b);
            let fast = self.block("ints");
            self.branch(ints, fast, other, int);
            self.builder.position_at_end(fast);
            let quick = self.int_arith(op, a, b);
            self.builder.build_unconditional_branch(merge).unwrap();
            incoming.push((quick, fast));
        }

        self.builder.position_at_end(other);
        let floats = self.both_floats(a, b);
        self.builder.build_conditional_branch(floats, floats_bb, slow).unwrap();

        self.builder.position_at_end(floats_bb);
        let (x, y) = (self.float_of_word(a), self.float_of_word(b));
        let result = match op {
            PrimOp::Add => self.builder.build_float_add(x, y, "fadd").unwrap(),
            PrimOp::Sub => self.builder.build_float_sub(x, y, "fsub").unwrap(),
            PrimOp::Mul => self.builder.build_float_mul(x, y, "fmul").unwrap(),
            _ => self.builder.build_float_div(x, y, "fdiv").unwrap(),
        };
        let (word, fits) = self.word_of_float(result);
        self.builder.build_conditional_branch(fits, merge, boxed).unwrap();
        incoming.push((word, floats_bb));

        // A result that is not its own word (an infinity, a NaN, -0.0, a
        // magnitude far from 1): the runtime allocates it.
        self.builder.position_at_end(boxed);
        let allocated = self.call_val("rt_float", &[result.into()]);
        self.builder.build_unconditional_branch(merge).unwrap();
        incoming.push((allocated, boxed));

        self.builder.position_at_end(slow);
        let general = self.call_val(name, &[a.into(), b.into()]);
        self.builder.build_unconditional_branch(merge).unwrap();
        incoming.push((general, slow));

        self.builder.position_at_end(merge);
        let phi = self.builder.build_phi(self.i64_t, "number").unwrap();
        for (value, block) in &incoming {
            phi.add_incoming(&[(value, *block)]);
        }
        phi.as_basic_value().into_int_value()
    }

    fn prim(&mut self, op: PrimOp, args: &[Expr], float: bool, int: bool) -> Option<IntValue<'ctx>> {
        // Floats, known to be: as doubles (`float_expr`).
        if float {
            if matches!(op, PrimOp::Add | PrimOp::Sub | PrimOp::Mul | PrimOp::FDiv | PrimOp::Neg) {
                let double = self.float_arithmetic(op, args)?;
                return Some(self.float_word(double));
            }
            if matches!(
                op,
                PrimOp::Eq | PrimOp::NotEq | PrimOp::Lt | PrimOp::Le | PrimOp::Gt | PrimOp::Ge
            ) {
                let flag = self.float_compare(op, args)?;
                let yes = self.foreign("rt_true_v");
                let no = self.foreign("rt_false_v");
                return Some(self.builder.build_select(flag, yes, no, "bool").unwrap().into_int_value());
            }
        }
        // `&&` and `||` short-circuit (`either`); the Bool is chosen at the end.
        if matches!(op, PrimOp::And | PrimOp::Or) {
            let flag = self.either(op, args)?;
            let yes = self.foreign("rt_true_v");
            let no = self.foreign("rt_false_v");
            return Some(self.builder.build_select(flag, yes, no, "bool").unwrap().into_int_value());
        }

        // Two Ints or two Floats are the common case of arithmetic and of a
        // comparison, and nearly every one of either is its own value word:
        // those are done here, in a few instructions, and only other
        // operands call the runtime.
        if matches!(op, PrimOp::Add | PrimOp::Sub | PrimOp::Mul | PrimOp::FDiv) {
            let sure = !float && op != PrimOp::FDiv && args.iter().all(|arg| int_word(arg, &self.steady));
            let a = self.gen(&args[0])?;
            let b = self.gen(&args[1])?;
            if sure {
                return Some(self.int_arith(op, a, b));
            }
            return Some(self.arith(op, a, b, int));
        }
        if op == PrimOp::IDiv {
            let a = self.gen(&args[0])?;
            let b = self.gen(&args[1])?;
            return Some(self.divide(Division::Quotient, a, b));
        }
        if matches!(
            op,
            PrimOp::Eq | PrimOp::NotEq | PrimOp::Lt | PrimOp::Le | PrimOp::Gt | PrimOp::Ge
        ) {
            let sure = args.iter().all(|arg| int_word(arg, &self.steady));
            let a = self.gen(&args[0])?;
            let b = self.gen(&args[1])?;
            let flag = if sure { self.compare_ints(op, a, b) } else { self.compare(op, a, b, int) };
            let yes = self.foreign("rt_true_v");
            let no = self.foreign("rt_false_v");
            return Some(
                self.builder
                    .build_select(flag, yes, no, "bool")
                    .unwrap()
                    .into_int_value(),
            );
        }
        if op == PrimOp::Append {
            // `a ++ b ++ c` as one call with all of them: what they come to
            // is made once, not once an operator.
            let mut operands = Vec::new();
            append_operands(args, &mut operands);
            if operands.len() > 2 {
                let mut items = Vec::with_capacity(operands.len());
                for operand in operands {
                    items.push(self.gen(operand)?);
                }
                let array = self.value_array(&items);
                return Some(self.call_val(
                    "rt_append_n",
                    &[self.i32c(items.len() as u32).into(), array.into()],
                ));
            }
        }

        let name = match op {
            PrimOp::Add => "rt_add",
            PrimOp::Sub => "rt_sub",
            PrimOp::Mul => "rt_mul",
            PrimOp::FDiv => "rt_fdiv",
            PrimOp::IDiv => "rt_idiv",
            PrimOp::Pow => "rt_pow",
            PrimOp::Neg => "rt_neg",
            PrimOp::Eq => "rt_eq",
            PrimOp::NotEq => "rt_neq",
            PrimOp::Lt => "rt_lt",
            PrimOp::Le => "rt_le",
            PrimOp::Gt => "rt_gt",
            PrimOp::Ge => "rt_ge",
            PrimOp::Append => "rt_append",
            PrimOp::Cons => "rt_cons",
            PrimOp::And | PrimOp::Or => unreachable!(),
        };
        let args = self.gen_all(args)?;
        let metas: Vec<BasicMetadataValueEnum> = args.iter().map(|a| (*a).into()).collect();
        Some(self.call_val(name, &metas))
    }
}

/// The operands of a run of `++`, in the order they are written.
fn append_operands<'e>(args: &'e [Expr], out: &mut Vec<&'e Expr>) {
    for arg in args {
        match arg {
            Expr::Prim { op: PrimOp::Append, args: inner, .. } => append_operands(inner, out),
            _ => out.push(arg),
        }
    }
}

/// Arithmetic the type checker found to be on Floats.
fn is_float_arithmetic(expr: &Expr) -> bool {
    matches!(
        expr,
        Expr::Prim {
            op: PrimOp::Add | PrimOp::Sub | PrimOp::Mul | PrimOp::FDiv | PrimOp::Neg,
            float: true,
            ..
        }
    )
}

/// Whether `name` is an operand of Float arithmetic or of a comparison of
/// Floats somewhere in `expr`: what makes it worth holding as a double.
fn used_as_float(expr: &Expr, name: &str) -> bool {
    if let Expr::Prim { args, float: true, .. } = expr {
        if args.iter().any(|arg| matches!(arg, Expr::Local(local) if local == name)) {
            return true;
        }
    }
    expr.children().into_iter().any(|child| used_as_float(child, name))
}

/// What `divide` works out.
#[derive(Clone, Copy, PartialEq)]
enum Division {
    Quotient,
    Remainder,
    Modulo,
}

/// Pair a function's parameter names with their incoming SSA values.
/// Whether `expr` is an Int's value word whatever happens, given that the
/// locals named in `ints` are: a whole number written out, one of those
/// locals, or a sum, a difference or a product of two such (which is worked
/// out on the words, and is the word of an Int: see `Codegen::int_arith`).
fn int_word(expr: &Expr, ints: &HashSet<String>) -> bool {
    match expr {
        Expr::Int(_) => true,
        Expr::Local(name) => ints.contains(name),
        Expr::Prim { op: PrimOp::Add | PrimOp::Sub | PrimOp::Mul, args, float: false, .. } => {
            args.iter().all(|arg| int_word(arg, ints))
        }
        _ => false,
    }
}

/// The parameters of a loop that are Ints' value words every time round if
/// they are the first time: each is handed on as itself, as a whole number
/// written out, or as arithmetic on those and on others of the same kind.
/// `count (n + 1) (acc + n)` has two; `count (n + 1) (acc + f n)` has one,
/// since what `f` answers is not known here. The type checker's word that a
/// parameter is an Int is what makes it a candidate and nothing more: what
/// is claimed is only what follows from the first words being Ints, and the
/// loop asks them that.
///
/// None for a loop that does no arithmetic on such a parameter, and compares
/// none: there is nothing to save in it.
fn steady_ints(function: &Function) -> Vec<String> {
    if !function.tail_recursive || function.ints.is_empty() {
        return Vec::new();
    }
    let own = &function.params[function.captures..];
    let mut calls: Vec<&Vec<Expr>> = Vec::new();
    let mut bound: HashSet<&str> = HashSet::new();
    survey(&function.body, &mut calls, &mut bound);
    if calls.iter().any(|args| args.len() != own.len()) {
        return Vec::new();
    }
    // A name bound again inside is not the parameter everywhere.
    let mut ints: HashSet<String> = own
        .iter()
        .filter(|name| {
            function.ints.contains(name)
                && !function.floats.contains(name)
                && !bound.contains(name.as_str())
                && function.params.iter().filter(|param| param == name).count() == 1
        })
        .cloned()
        .collect();
    loop {
        let mut dropped = Vec::new();
        for args in &calls {
            for (name, arg) in own.iter().zip(args.iter()) {
                if ints.contains(name) && !int_word(arg, &ints) {
                    dropped.push(name.clone());
                }
            }
        }
        if dropped.is_empty() {
            break;
        }
        for name in dropped {
            ints.remove(&name);
        }
    }
    if !operand_of_ints(&function.body, &ints) {
        return Vec::new();
    }
    own.iter().filter(|name| ints.contains(*name)).cloned().collect()
}

/// The tail calls in `expr`, and the names it binds.
fn survey<'e>(expr: &'e Expr, calls: &mut Vec<&'e Vec<Expr>>, bound: &mut HashSet<&'e str>) {
    match expr {
        Expr::TailCall { args } => calls.push(args),
        Expr::Let { name, .. } => {
            bound.insert(name);
        }
        Expr::LetRec { bindings, .. } => bound.extend(bindings.iter().map(|(name, _)| name.as_str())),
        Expr::Case { temp, branches, .. } => {
            bound.insert(temp);
            for branch in branches {
                bound.extend(branch.bindings.iter().map(|(name, _)| name.as_str()));
            }
        }
        _ => {}
    }
    for child in expr.children() {
        survey(child, calls, bound);
    }
}

/// Whether one of `ints` is an operand of arithmetic or of a comparison
/// somewhere in `expr`, or what `toFloat` is given.
fn operand_of_ints(expr: &Expr, ints: &HashSet<String>) -> bool {
    let is = |arg: &Expr| matches!(arg, Expr::Local(local) if ints.contains(local));
    let here = match expr {
        Expr::Prim { args, float: false, .. } => args.iter().any(is),
        Expr::CallBuiltin { symbol, args } => symbol == "rtk$Basics$toFloat" && args.iter().any(is),
        _ => false,
    };
    here || expr.children().into_iter().any(|child| operand_of_ints(child, ints))
}

/// A parameter as a function is given it: a value word, a value word that
/// is a Float the body wants as a double, or the double.
#[derive(Clone, Copy)]
enum Param<'ctx> {
    Word(IntValue<'ctx>),
    WordOfDouble(IntValue<'ctx>),
    Double(FloatValue<'ctx>),
}
