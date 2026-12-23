//! Compile the native backend's runtime (a standalone Rust file) into both
//! a static library and LLVM bitcode, stashed in OUT_DIR. `generate::native`
//! embeds both: it links the `.a` (which bundles std and the real symbols)
//! and merges the `.bc` into each program module so LLVM can inline the
//! runtime (rt_add, rt_ctor, rt_apply, the list kernels …) into generated
//! code — cross-module inlining without a separate LTO link step.
//!
//! The bitcode must be readable by the inkwell/llvm-sys LLVM (16), so the
//! runtime is built with a matching LLVM-16 rustc toolchain (1.72.1) rather
//! than whatever the host default is. Built with `panic = abort` so a panic
//! never unwinds across the C ABI into generated code.

use std::env;
use std::path::PathBuf;
use std::process::Command;

/// A rustc toolchain whose bundled LLVM matches the backend's (LLVM 16).
const RUNTIME_TOOLCHAIN: &str = "+1.72.1";

/// What the runtime's `kernel_fns!` table says each kernel function takes,
/// as a sorted list the compiler looks a symbol up in: a call that gives a
/// kernel function all its arguments is made to the function itself, and the
/// compiler has to know that it does. Written whether or not the native
/// backend is built, because the lowering that reads it always is.
fn write_kernel_arities(source: &str, out_dir: &std::path::Path) {
    let bytes = std::fs::read(source).expect("read the native runtime");
    let text = String::from_utf8_lossy(&bytes);
    let start = text.find("\nkernel_fns! {").expect("the kernel_fns! table");
    let table = &text[start..];
    let table = &table[..table.find("\n}").expect("the end of the table")];
    let mut entries: Vec<(String, usize)> = Vec::new();
    for line in table.lines() {
        // `G_MAYBE_MAP "$Maybe$map" maybe_map, 2;`
        let line = line.trim();
        if !line.starts_with("G_") {
            continue;
        }
        let mut quoted = line.split('"');
        let (Some(_), Some(symbol), Some(rest)) = (quoted.next(), quoted.next(), quoted.next())
        else {
            panic!("kernel_fns! line not understood: {line}");
        };
        let arity = rest
            .split(',')
            .nth(1)
            .and_then(|after| after.trim().split(';').next())
            .and_then(|digits| digits.trim().parse::<usize>().ok())
            .unwrap_or_else(|| panic!("kernel_fns! line without an arity: {line}"));
        entries.push((symbol.to_string(), arity));
    }
    assert!(entries.len() > 100, "the kernel_fns! table was not found whole");
    entries.sort();
    let mut out = String::from("pub(crate) static KERNEL_ARITIES: &[(&str, usize)] = &[\n");
    for (symbol, arity) in &entries {
        out.push_str(&format!("    ({symbol:?}, {arity}),\n"));
    }
    out.push_str("];\n");
    std::fs::write(out_dir.join("kernel_arities.rs"), out).expect("write kernel_arities.rs");
}

fn main() {
    println!("cargo:rerun-if-changed=src/generate/native_runtime.rs");
    write_kernel_arities(
        "src/generate/native_runtime.rs",
        &PathBuf::from(env::var("OUT_DIR").unwrap()),
    );

    // Every artifact below exists for the native backend. Without that feature
    // nothing includes them, and the build needs neither LLVM, a C compiler,
    // nor the pinned rustc — which is what lets alm build on a platform that
    // has none of them.
    if env::var_os("CARGO_FEATURE_NATIVE").is_none() {
        return;
    }

    let source = "src/generate/native_runtime.rs";
    println!("cargo:rerun-if-changed={}", source);
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());

    // The runtime, tuned by default to the machine building it so it inlines
    // into host codegen.
    //
    // `native` is right for a compiler that stays on the machine that built it
    // and wrong for a distributed one: this runtime is linked into every
    // program the compiler produces, so a build machine with instructions the
    // user's CPU lacks would make those programs fault. A release build sets
    // ALM_RUNTIME_TARGET_CPU to a baseline instead.
    println!("cargo:rerun-if-env-changed=ALM_RUNTIME_TARGET_CPU");
    let cpu = env::var("ALM_RUNTIME_TARGET_CPU")
        .ok()
        .filter(|cpu| !cpu.is_empty())
        .unwrap_or_else(|| "native".to_string());
    build_runtime(
        source,
        &out_dir,
        "alm_runtime",
        &["-C", &format!("target-cpu={cpu}")],
    );

    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        largest_last(&out_dir.join("libalm_runtime.a"), &out_dir.join("rtmembers"));
    }

    // Regex glue: a sibling crate that wraps `fancy-regex` behind a C ABI, so
    // the elm/regex kernels have a real engine without vendoring one into the
    // single-file runtime. It has crate dependencies, so it's built with cargo
    // (host default toolchain — it needs no LLVM-16 bitcode, only a linkable
    // archive) into an isolated target dir to avoid contending with the outer
    // build's lock. The `.a` is embedded and linked into native programs.
    build_regex_glue(&out_dir);

    // The custom Immix-lite collector's register-spill trampoline.
    let immix_src = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap())
        .join("src/generate/immix_gc.c");
    println!("cargo:rerun-if-changed={}", immix_src.display());
    let immix_obj = out_dir.join("immix_gc.o");
    let ok = Command::new("cc")
        .args(["-O2", "-c"])
        .arg(&immix_src)
        .arg("-o")
        .arg(&immix_obj)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    assert!(ok, "compiling immix_gc.c failed");

    // setjmp/longjmp shim for Bytes.Decode failure (the native twin of the JS
    // runtime's exception-based decode abort). In C because `setjmp` needs
    // `returns_twice` codegen that a plain Rust extern declaration does not
    // guarantee. Compiled to one object and linked into native programs.
    let jmp_src = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap())
        .join("src/generate/bytes_jmp.c");
    println!("cargo:rerun-if-changed={}", jmp_src.display());
    let jmp_obj = out_dir.join("bytes_jmp.o");
    let status = Command::new("cc")
        .arg("-O2")
        .arg("-c")
        .arg(&jmp_src)
        .arg("-o")
        .arg(&jmp_obj)
        .status()
        .unwrap_or_else(|e| panic!("compiling bytes_jmp.c: {e}"));
    assert!(status.success(), "compiling the bytes_jmp shim failed");

    // What stands in for the regex engine in a program that has no use for
    // one (see the file).
    let none_src = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap())
        .join("src/generate/regex_none.c");
    println!("cargo:rerun-if-changed={}", none_src.display());
    let status = Command::new("cc")
        .arg("-O2")
        .arg("-c")
        .arg(&none_src)
        .arg("-o")
        .arg(out_dir.join("regex_none.o"))
        .status()
        .unwrap_or_else(|e| panic!("compiling regex_none.c: {e}"));
    assert!(status.success(), "compiling regex_none.c failed");

    // One number for everything a native program is linked with. The compiler
    // keeps those files between builds instead of writing them out each time,
    // and this is how it knows the ones it finds are the ones it carries.
    // FNV-1a: it has to be the same number on every run, which the standard
    // library's hasher does not promise across versions.
    let mut id: u64 = 0xcbf2_9ce4_8422_2325;
    for name in ["libalm_runtime.a", "libalm_regex.o", "regex_none.o", "bytes_jmp.o", "immix_gc.o"] {
        let bytes = std::fs::read(out_dir.join(name)).unwrap_or_else(|e| panic!("reading {name}: {e}"));
        for byte in (bytes.len() as u64).to_le_bytes().iter().chain(&bytes) {
            id = (id ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    println!("cargo:rustc-env=ALM_LINK_INPUTS_ID={id:016x}");
}

/// The members of an archive put in order of size, the largest last.
///
/// Apple's linker reads every member of an archive it is given, on several
/// threads, and how it shares them out depends on where they are: with the
/// few large ones side by side at the front, which is where rustc puts the
/// runtime and the standard library (ahead of 300 compiler intrinsics of a
/// few hundred bytes each), one thread gets most of the work. The same
/// members with the large ones at the end link a program in 29 ms where it
/// took 33, every time a program is linked. Which members there are, and
/// what the linker takes from them, is the same either way.
///
/// Left as it was if anything here does not go as expected.
fn largest_last(archive: &PathBuf, scratch: &PathBuf) {
    let listed = |archive: &PathBuf| -> Option<Vec<String>> {
        let listing = Command::new("ar").arg("t").arg(archive).output().ok()?;
        let names = String::from_utf8(listing.stdout).ok()?;
        Some(names.lines().filter(|name| !name.starts_with("__.SYMDEF")).map(str::to_string).collect())
    };
    let reordered = || -> Option<()> {
        let _ = std::fs::remove_dir_all(scratch);
        std::fs::create_dir_all(scratch).ok()?;
        let members = listed(archive)?;
        // Extracted by name: two members of one name would be one file.
        let mut names = members.clone();
        names.sort();
        names.dedup();
        if names.len() != members.len() {
            return None;
        }
        let extracted = Command::new("ar").current_dir(scratch).arg("x").arg(archive).status().ok()?;
        if !extracted.success() {
            return None;
        }
        let mut sized: Vec<(u64, String)> = members
            .iter()
            .map(|name| Some((std::fs::metadata(scratch.join(name)).ok()?.len(), name.clone())))
            .collect::<Option<_>>()?;
        sized.sort();
        let rebuilt = scratch.join("rebuilt.a");
        let made = Command::new("libtool")
            .current_dir(scratch)
            .args(["-static", "-o"])
            .arg(&rebuilt)
            .args(sized.iter().map(|(_, name)| name))
            .output()
            .ok()?;
        if !made.status.success() || listed(&rebuilt)?.len() != members.len() {
            return None;
        }
        std::fs::rename(&rebuilt, archive).ok()
    };
    if reordered().is_none() {
        println!("cargo:warning=the runtime archive was left in the order rustc wrote it");
    }
    let _ = std::fs::remove_dir_all(scratch);
}

fn build_regex_glue(out_dir: &PathBuf) {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let glue_src = manifest_dir.join("../alm-regex/src/lib.rs");
    println!("cargo:rerun-if-changed={}", glue_src.display());
    let rx_target = out_dir.join("rxbuild");
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let status = Command::new(cargo)
        .args(["build", "--release", "-p", "alm-regex", "--target-dir"])
        .arg(&rx_target)
        // Match the runtime's `panic=abort`: a panic must never unwind across
        // the C ABI, and it drops std's unwinding symbols (`_rust_eh_personality`)
        // that would otherwise clash with the runtime archive's std at link.
        .env("RUSTFLAGS", "-C panic=abort")
        .status()
        .unwrap_or_else(|e| panic!("building alm-regex glue: {e}"));
    assert!(status.success(), "building the alm-regex glue crate failed");

    // The glue archive statically bundles its own `std` (and `fancy-regex`),
    // which would collide with the runtime archive's `std` at link
    // (`rust_eh_personality`, allocator shims, …). Merge the glue's objects
    // into ONE relocatable object and localize every symbol except the C entry
    // points, so its private `std` copy is self-contained and only `alm_rx_*`
    // is visible to the final link.
    let glue_a = rx_target.join("release/libalm_regex.a");
    let merge_dir = out_dir.join("rxmerge");
    let _ = std::fs::remove_dir_all(&merge_dir);
    std::fs::create_dir_all(&merge_dir).unwrap();
    let ar_ok = Command::new("ar")
        .current_dir(&merge_dir)
        .arg("x")
        .arg(&glue_a)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    assert!(ar_ok, "extracting the regex glue archive failed");
    // Mach-O prefixes C symbols with an underscore; ELF does not.
    let mach_o = env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos");
    let prefix = if mach_o { "_" } else { "" };
    let exports = merge_dir.join("exports.txt");
    let names = ["compile", "contains", "find", "split", "free"]
        .map(|n| format!("{prefix}alm_rx_{n}\n"))
        .concat();
    std::fs::write(&exports, names).unwrap();
    let objs: Vec<PathBuf> = std::fs::read_dir(&merge_dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().map(|x| x == "o").unwrap_or(false))
        .collect();
    let merged = out_dir.join("libalm_regex.o");
    let mut cmd = Command::new("ld");
    cmd.arg("-r");
    // Apple's ld localizes as it merges; GNU ld has no equivalent, so there the
    // merge and the localizing are two steps (objcopy, below).
    if mach_o {
        cmd.arg("-exported_symbols_list").arg(&exports);
    }
    cmd.args(&objs);
    cmd.arg("-o").arg(&merged);
    let ld_ok = cmd.status().map(|s| s.success()).unwrap_or(false);
    assert!(ld_ok, "ld -r merge of the regex glue failed");
    if !mach_o {
        let keep = Command::new("objcopy")
            .arg(format!("--keep-global-symbols={}", exports.display()))
            .arg(&merged)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(keep, "objcopy localizing of the regex glue failed");
    }
}

fn build_runtime(source: &str, out_dir: &PathBuf, crate_name: &str, extra: &[&str]) {
    let status = Command::new("rustc")
        .arg(RUNTIME_TOOLCHAIN)
        .args([
            "--edition",
            "2021",
            "--crate-name",
            crate_name,
            "--crate-type",
            "staticlib",
            "--emit=llvm-bc,link",
            "-C",
            "panic=abort",
            "-C",
            "opt-level=2",
            "-C",
            "overflow-checks=off",
            "-C",
            "debug-assertions=off",
            "--cap-lints",
            "allow",
        ])
        .args(extra)
        .arg(source)
        .arg("--out-dir")
        .arg(out_dir)
        .status()
        .unwrap_or_else(|e| {
            panic!(
                "failed to invoke `rustc {RUNTIME_TOOLCHAIN}` for {crate_name}: {e}\n\
                 install it with: rustup toolchain install 1.72.1 --profile minimal"
            )
        });
    assert!(
        status.success(),
        "building the {crate_name} runtime failed (needs the {RUNTIME_TOOLCHAIN} toolchain)"
    );
}
