//! Print the instructions of one function of a wasm module, by the index a
//! trap names (`wasm-function[49]`):
//!
//!     cargo run --release --example wasmdump -- out.wasm 49
//!
//! `ALM_WASM_LAYOUT=1 alm make ...` says which source function has the index.
use wasmparser::{Parser, Payload, TypeRef};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let bytes = std::fs::read(&args[1]).expect("read the module");
    let wanted: u32 = args[2].parse().expect("a function index");
    let mut index = 0u32;
    for payload in Parser::new(0).parse_all(&bytes) {
        match payload.expect("a well-formed module") {
            Payload::ImportSection(imports) => {
                for import in imports.into_imports() {
                    if matches!(import.expect("an import").ty, TypeRef::Func(_)) {
                        index += 1;
                    }
                }
            }
            Payload::CodeSectionEntry(body) => {
                if index == wanted {
                    let locals = body.get_locals_reader().expect("locals");
                    for local in locals {
                        let (count, ty) = local.expect("a local");
                        println!("  (local {count} x {ty:?})");
                    }
                    let mut depth = 0usize;
                    let ops = body.get_operators_reader().expect("operators");
                    for item in ops.into_iter_with_offsets() {
                        let (op, offset) = item.expect("an operator");
                        let text = format!("{op:?}");
                        if text.starts_with("End") || text.starts_with("Else") {
                            depth = depth.saturating_sub(1);
                        }
                        println!("{offset:#07x} {}{text}", "  ".repeat(depth));
                        if ["Block", "Loop", "If", "Else"].iter().any(|k| text.starts_with(k)) {
                            depth += 1;
                        }
                    }
                }
                index += 1;
            }
            _ => {}
        }
    }
}
