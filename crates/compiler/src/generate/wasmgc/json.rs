//! `Json.Encode` and `Json.Decode` for the WebAssembly back end.
//!
//! A JSON value is held as the Elm value it is wherever there is one: a
//! string is the `String`, a number the `Int` (when it is whole and a double
//! holds it exactly) or else the `Float`. `null` is the shared nullary
//! constructor 0, a boolean the constructor 1 of an `i31`, and an array or an
//! object a `T_CTOR` whose tag says which and whose arguments *are* the
//! items, or the keys and values in turn. So reading `"abc"` or `12` makes
//! nothing but the string or the number, an array is its items and one
//! struct, and an object has no pair per field.
//!
//! A decoder is a `T_CTOR` of its kind and its parts, and `json_step` walks
//! one over a value. What it returns is what was decoded, or `G_JFAIL`: there
//! is no `Result` made at every step, and why a step failed is left in three
//! globals until somebody wants to know (`maybe`, and a `oneOf` that goes on
//! to succeed, never do). `json_run` makes the `Result` and the `Error`, once.

use super::*;

/// The tags of an array and of an object: no constructor of a program's own
/// has these, so that `==` can tell an object when it meets one.
pub(super) const J_ARR: i32 = 0x4A41_5252;
pub(super) const J_OBJ: i32 = 0x4A4F_424A;

/// The values being read into the array or object not yet closed, and how
/// many there are: an array or object is made once, at its length.
pub(super) const G_JSTACK: u32 = G_ORDERS + 1;
pub(super) const G_JSP: u32 = G_ORDERS + 2;
/// Why the last step failed: 0 with an error already made in `G_JERR_A`, or
/// one of the `E_*` with the value it was about there and what else the
/// message needs in `G_JERR_B`.
pub(super) const G_JERR_CODE: u32 = G_ORDERS + 3;
pub(super) const G_JERR_A: u32 = G_ORDERS + 4;
pub(super) const G_JERR_B: u32 = G_ORDERS + 5;
/// The keys last read, by a hash of their bytes: the objects of one text
/// have the same few, and each is made once.
pub(super) const G_JKEYS: u32 = G_ORDERS + 6;
/// What `json_step` returns when it fails.
pub(super) const G_JFAIL: u32 = G_ORDERS + 7;
pub(super) const G_JTRUE: u32 = G_ORDERS + 8;
pub(super) const G_JFALSE: u32 = G_ORDERS + 9;
pub(super) const JSON_GLOBALS: u32 = 9;

const E_STRING: i32 = 1;
const E_INT: i32 = 2;
const E_FLOAT: i32 = 3;
const E_BOOL: i32 = 4;
const E_NULL: i32 = 5;
const E_LIST: i32 = 6;
const E_ARRAY: i32 = 7;
const E_OBJECT: i32 = 8;
const E_FIELD: i32 = 9; // B: the field's name
const E_INDEX: i32 = 10; // B: the index asked for
const E_FAIL: i32 = 11; // B: the message
const E_ONE: i32 = 12;

const MESSAGES: [(i32, &str); 9] = [
    (E_STRING, "Expecting a STRING"),
    (E_INT, "Expecting an INT"),
    (E_FLOAT, "Expecting a FLOAT"),
    (E_BOOL, "Expecting a BOOL"),
    (E_NULL, "Expecting null"),
    (E_LIST, "Expecting a LIST"),
    (E_ARRAY, "Expecting an ARRAY"),
    (E_OBJECT, "Expecting an OBJECT"),
    (E_ONE, "Expecting a JSON ARRAY with at least ONE element"),
];

/// The helpers of this file, by their place in `Codegen::jx`.
pub(super) const JX_STEP: usize = 0;
pub(super) const JX_GRAB: usize = 1;
pub(super) const JX_WRAP: usize = 2;
pub(super) const JX_FIX: usize = 3;
pub(super) const JX_PUSH: usize = 4;
pub(super) const JX_PKEY: usize = 5;
pub(super) const JX_PLIT: usize = 6;
pub(super) const JX_NUMBER: usize = 7;
pub(super) const JX_DEDUPE: usize = 8;
pub(super) const JX_STR_EQ: usize = 9;
pub(super) const JX_FIND: usize = 10;
pub(super) const JX_FIELD_AT: usize = 11;
pub(super) const JX_OBJ_EQ: usize = 12;
pub(super) const JX_ARR_OF_LIST: usize = 13;
pub(super) const JX_ARR_MAP: usize = 14;
pub(super) const JX_OBJ_OF_LIST: usize = 15;
pub(super) const JX_ERR_STR: usize = 16;
pub(super) const JX_INDENT: usize = 17;
pub(super) const JX_ARR_FIELD: usize = 18;
pub(super) const JX_COUNT: usize = 19;

/// The function types the helpers have, as `build` numbered them.
pub(super) struct JsonTypes {
    pub ft1: u32,
    pub ft2: u32,
    pub ret: u32,         // () -> eqref
    pub void_of: u32,     // eqref -> ()
    pub i32_of_two: u32,  // (eqref, eqref) -> i32
    pub i32_of_i32s: u32, // (i32, i32) -> i32
}

/// A function being written: `Function` with its instructions as methods,
/// and locals handed out by type rather than counted by hand.
pub(super) struct Asm {
    pub f: Function,
    next: [u32; 6],
    end: [u32; 6],
}

const POOLS: [u32; 6] = [14, 14, 2, 3, 5, 4];

#[allow(dead_code)]
impl Asm {
    pub fn new(params: u32) -> Asm {
        let f = Function::new([
            (POOLS[0], ValType::I32),
            (POOLS[1], eqref()),
            (POOLS[2], ValType::I64),
            (POOLS[3], ValType::F64),
            (POOLS[4], ref_null_to(T_ARR)),
            (POOLS[5], ref_null_to(T_STR)),
        ]);
        let mut next = [0; 6];
        let mut end = [0; 6];
        let mut at = params;
        for p in 0..6 {
            next[p] = at;
            at += POOLS[p];
            end[p] = at;
        }
        Asm { f, next, end }
    }
    fn take(&mut self, pool: usize) -> u32 {
        let l = self.next[pool];
        assert!(l < self.end[pool], "json: out of locals in pool {pool}");
        self.next[pool] += 1;
        l
    }
    pub fn i32(&mut self) -> u32 { self.take(0) }
    pub fn eq(&mut self) -> u32 { self.take(1) }
    pub fn i64(&mut self) -> u32 { self.take(2) }
    pub fn f64(&mut self) -> u32 { self.take(3) }
    pub fn arr(&mut self) -> u32 { self.take(4) }
    pub fn s(&mut self) -> u32 { self.take(5) }
    pub fn finish(mut self) -> Function {
        self.f.instruction(&Instruction::End);
        self.f
    }

    pub fn op(&mut self, i: Instruction) -> &mut Self { self.f.instruction(&i); self }
    pub fn get(&mut self, l: u32) -> &mut Self { self.op(Instruction::LocalGet(l)) }
    pub fn set(&mut self, l: u32) -> &mut Self { self.op(Instruction::LocalSet(l)) }
    pub fn tee(&mut self, l: u32) -> &mut Self { self.op(Instruction::LocalTee(l)) }
    pub fn gget(&mut self, g: u32) -> &mut Self { self.op(Instruction::GlobalGet(g)) }
    pub fn gset(&mut self, g: u32) -> &mut Self { self.op(Instruction::GlobalSet(g)) }
    pub fn c(&mut self, n: i32) -> &mut Self { self.op(Instruction::I32Const(n)) }
    pub fn c64(&mut self, n: i64) -> &mut Self { self.op(Instruction::I64Const(n)) }
    pub fn cf(&mut self, x: f64) -> &mut Self { self.op(Instruction::F64Const(x.into())) }
    pub fn call(&mut self, idx: u32) -> &mut Self { self.op(Instruction::Call(idx)) }
    pub fn rcall(&mut self, idx: u32) -> &mut Self { self.op(Instruction::ReturnCall(idx)) }
    pub fn ret(&mut self) -> &mut Self { self.op(Instruction::Return) }
    pub fn drop_(&mut self) -> &mut Self { self.op(Instruction::Drop) }
    pub fn if_(&mut self) -> &mut Self { self.op(Instruction::If(BlockType::Empty)) }
    pub fn if_eq(&mut self) -> &mut Self { self.op(Instruction::If(BlockType::Result(eqref()))) }
    pub fn if_i32(&mut self) -> &mut Self { self.op(Instruction::If(BlockType::Result(ValType::I32))) }
    pub fn else_(&mut self) -> &mut Self { self.op(Instruction::Else) }
    pub fn end(&mut self) -> &mut Self { self.op(Instruction::End) }
    pub fn block(&mut self) -> &mut Self { self.op(Instruction::Block(BlockType::Empty)) }
    pub fn loop_(&mut self) -> &mut Self { self.op(Instruction::Loop(BlockType::Empty)) }
    pub fn br(&mut self, n: u32) -> &mut Self { self.op(Instruction::Br(n)) }
    pub fn br_if(&mut self, n: u32) -> &mut Self { self.op(Instruction::BrIf(n)) }
    pub fn test(&mut self, ty: u32) -> &mut Self {
        self.op(Instruction::RefTestNonNull(HeapType::Concrete(ty)))
    }
    pub fn test_i31(&mut self) -> &mut Self {
        self.op(Instruction::RefTestNonNull(HeapType::Abstract { shared: false, ty: AbstractHeapType::I31 }))
    }
    pub fn cast(&mut self, ty: u32) -> &mut Self { self.op(cast_to(ty)) }
    /// The `i32` of an `i31` reference.
    pub fn i31get(&mut self) -> &mut Self {
        self.op(Instruction::RefCastNonNull(HeapType::Abstract { shared: false, ty: AbstractHeapType::I31 }))
            .op(Instruction::I31GetS)
    }
    pub fn i31(&mut self) -> &mut Self { self.op(Instruction::RefI31) }
    pub fn is_null(&mut self) -> &mut Self { self.op(Instruction::RefIsNull) }
    pub fn ref_eq(&mut self) -> &mut Self { self.op(Instruction::RefEq) }
    pub fn null(&mut self) -> &mut Self { self.op(Instruction::RefNull(eq_heap())) }
    pub fn null_of(&mut self, ty: u32) -> &mut Self { self.op(Instruction::RefNull(HeapType::Concrete(ty))) }
    pub fn sget(&mut self, ty: u32, field: u32) -> &mut Self {
        self.op(Instruction::StructGet { struct_type_index: ty, field_index: field })
    }
    pub fn snew(&mut self, ty: u32) -> &mut Self { self.op(Instruction::StructNew(ty)) }
    pub fn aget(&mut self) -> &mut Self { self.op(Instruction::ArrayGet(T_ARR)) }
    pub fn aset(&mut self) -> &mut Self { self.op(Instruction::ArraySet(T_ARR)) }
    /// A byte of a string.
    pub fn byte(&mut self) -> &mut Self { self.op(Instruction::ArrayGetU(T_STR)) }
    pub fn alen(&mut self) -> &mut Self { self.op(Instruction::ArrayLen) }
    /// An array of the length on the stack, of nulls (or zeros).
    pub fn anew(&mut self, ty: u32) -> &mut Self { self.op(Instruction::ArrayNewDefault(ty)) }
    pub fn afix(&mut self, n: u32) -> &mut Self {
        self.op(Instruction::ArrayNewFixed { array_type_index: T_ARR, array_size: n })
    }
    pub fn acopy(&mut self, ty: u32) -> &mut Self {
        self.op(Instruction::ArrayCopy { array_type_index_dst: ty, array_type_index_src: ty })
    }
    pub fn add(&mut self) -> &mut Self { self.op(Instruction::I32Add) }
    pub fn sub(&mut self) -> &mut Self { self.op(Instruction::I32Sub) }
    pub fn mul(&mut self) -> &mut Self { self.op(Instruction::I32Mul) }
    pub fn and(&mut self) -> &mut Self { self.op(Instruction::I32And) }
    pub fn or(&mut self) -> &mut Self { self.op(Instruction::I32Or) }
    pub fn xor(&mut self) -> &mut Self { self.op(Instruction::I32Xor) }
    pub fn shl(&mut self) -> &mut Self { self.op(Instruction::I32Shl) }
    pub fn shru(&mut self) -> &mut Self { self.op(Instruction::I32ShrU) }
    pub fn eqz(&mut self) -> &mut Self { self.op(Instruction::I32Eqz) }
    pub fn eq_(&mut self) -> &mut Self { self.op(Instruction::I32Eq) }
    pub fn ne(&mut self) -> &mut Self { self.op(Instruction::I32Ne) }
    pub fn lt(&mut self) -> &mut Self { self.op(Instruction::I32LtS) }
    pub fn le(&mut self) -> &mut Self { self.op(Instruction::I32LeS) }
    pub fn gt(&mut self) -> &mut Self { self.op(Instruction::I32GtS) }
    pub fn ge(&mut self) -> &mut Self { self.op(Instruction::I32GeS) }
    pub fn ltu(&mut self) -> &mut Self { self.op(Instruction::I32LtU) }
    pub fn str(&mut self, s: &str) -> &mut Self { push_str_const(&mut self.f, s); self }
    pub fn nullary(&mut self, tag: i32) -> &mut Self { push_nullary_ctor(&mut self.f, tag); self }
    /// `l += n`.
    pub fn bump(&mut self, l: u32, n: i32) -> &mut Self { self.get(l).c(n).add().set(l) }
    /// Argument `n` of the constructor in `l`.
    pub fn arg(&mut self, l: u32, n: i32) -> &mut Self {
        self.get(l).cast(T_CTOR).sget(T_CTOR, 1).c(n).aget()
    }
    /// The tag of the constructor in `l`, or -1 where `l` holds something else
    /// (a string or a number, among JSON values).
    pub fn tag_of(&mut self, l: u32) -> &mut Self {
        self.get(l).test(T_CTOR).if_i32().get(l).cast(T_CTOR).sget(T_CTOR, 0).else_().c(-1).end()
    }
    /// The step failed: say why (`G_JERR_B` is the caller's to set first) and
    /// return.
    pub fn jfail(&mut self, code: i32, val: u32) -> &mut Self {
        self.c(code).gset(G_JERR_CODE).get(val).gset(G_JERR_A).gget(G_JFAIL).ret()
    }
    /// With a decoder and a value on the stack: take the step, leave what it
    /// decoded in `r`, and return should it have failed.
    pub fn try_(&mut self, step: u32, r: u32) -> &mut Self {
        self.call(step).tee(r).gget(G_JFAIL).ref_eq().if_().get(r).ret().end()
    }
    /// A list of the `n` items of the array in `data` (both locals), which is
    /// the list's from now on. `n` is not 0.
    pub fn list_of(&mut self, n: u32, data: u32) -> &mut Self {
        self.get(n).c(0).get(data).cast(T_ARR);
        list_wrap(&mut self.f);
        self
    }
}

impl<'a> Codegen<'a> {
    /// The bodies of this file's helpers with their types, in `JX_*` order.
    pub(super) fn json_helpers(&self, t: &JsonTypes) -> Vec<(u32, Function)> {
        vec![
            (t.ft2, self.emit_json_step()),
            (t.ret, self.emit_json_err_grab()),
            (t.ft2, self.emit_json_err_wrap()),
            (t.ft1, self.emit_json_err_fix()),
            (t.void_of, self.emit_json_push()),
            (t.ret, self.emit_json_pkey()),
            (t.i32_of_i32s, self.emit_json_plit()),
            (t.ft1, self.emit_json_number()),
            (t.ft1, self.emit_json_dedupe()),
            (t.i32_of_two, self.emit_json_str_eq()),
            (t.i32_of_two, self.emit_json_find()),
            (t.i32_of_two, self.emit_json_field_at()),
            (t.i32_of_two, self.emit_json_obj_eq()),
            (t.ft1, self.emit_json_arr_of_list()),
            (t.ft2, self.emit_json_arr_map()),
            (t.ft1, self.emit_json_obj_of_list()),
            (t.ft2, self.emit_json_err_str()),
            (t.ft1, self.emit_json_indent()),
            (t.ft2, self.emit_json_arr_field()),
        ]
    }

    // ---- Decoding ----------------------------------------------------------

    /// json_step(decoder, value) : what the decoder makes of the value, or
    /// `G_JFAIL`. Decoder tags: 0 string, 1 int, 2 float, 3 bool, 4 value,
    /// 5 null, 6 list, 7 array, 8 field, 9 index, 10 at, 11 keyValuePairs,
    /// 12 dict, 13 maybe, 14 nullable, 15 map, 16 map2, 17 map3, 18 andThen,
    /// 19 oneOf, 20 succeed, 21 fail, 22 lazy, 23 map4, 24 map5, 25 oneOrMore,
    /// 26 map6, 27 map7, 28 map8.
    fn emit_json_step(&self) -> Function {
        const TAGS: u32 = 29;
        let step = self.jx[JX_STEP];
        let wrap = self.jx[JX_WRAP];
        let grab = self.jx[JX_GRAB];
        let mut a = Asm::new(2);
        let (dec, val) = (0, 1);
        let (t, vt, n, i, k) = (a.i32(), a.i32(), a.i32(), a.i32(), a.i32());
        let (r, sub, names, cur, name) = (a.eq(), a.eq(), a.eq(), a.eq(), a.eq());
        let xs: Vec<u32> = (0..8).map(|_| a.eq()).collect();
        let (args, items, out) = (a.arr(), a.arr(), a.arr());
        let x = a.f64();

        a.get(dec).cast(T_CTOR).sget(T_CTOR, 0).set(t);
        a.get(dec).cast(T_CTOR).sget(T_CTOR, 1).set(args);
        a.tag_of(val).set(vt);
        a.block();
        for _ in 0..TAGS {
            a.block();
        }
        a.get(t).op(Instruction::BrTable((0..TAGS).collect::<Vec<u32>>().into(), TAGS));

        // 0 string
        a.end();
        a.get(val).test(T_STR).if_().get(val).ret().end();
        a.jfail(E_STRING, val);

        // 1 int: a whole number, however it is held
        a.end();
        a.get(val).test_i31().if_().get(val).ret().end();
        a.get(val).test(T_INT).if_().get(val).ret().end();
        a.get(val).test(T_FLOAT).if_();
        a.get(val).cast(T_FLOAT).sget(T_FLOAT, 0).set(x);
        a.get(x).get(x).op(Instruction::F64Trunc).op(Instruction::F64Eq);
        a.get(x).get(x).op(Instruction::F64Sub).cf(0.0).op(Instruction::F64Eq).and().if_();
        a.get(x).op(Instruction::I64TruncSatF64S).call(self.box_int_idx).ret();
        a.end();
        a.end();
        a.jfail(E_INT, val);

        // 2 float: any number
        a.end();
        a.get(val).test(T_FLOAT).if_().get(val).ret().end();
        a.get(val).test_i31().get(val).test(T_INT).or().if_();
        a.get(val).call(self.unbox_int_idx).op(Instruction::F64ConvertI64S).snew(T_FLOAT).ret();
        a.end();
        a.jfail(E_FLOAT, val);

        // 3 bool
        a.end();
        a.get(vt).c(1).eq_().if_().arg(val, 0).ret().end();
        a.jfail(E_BOOL, val);

        // 4 value
        a.end();
        a.get(val).ret();

        // 5 null
        a.end();
        a.get(vt).eqz().if_().get(args).c(0).aget().ret().end();
        a.jfail(E_NULL, val);

        // 6 list, 7 array
        for is_array in [false, true] {
            a.end();
            a.get(vt).c(J_ARR).ne().if_().jfail(if is_array { E_ARRAY } else { E_LIST }, val).end();
            a.get(val).cast(T_CTOR).sget(T_CTOR, 1).set(items);
            a.get(items).alen().tee(n).eqz().if_();
            push_empty_list(&mut a.f);
            if is_array {
                a.call(self.list_to_array_idx);
            }
            a.ret();
            a.end();
            a.get(n).anew(T_ARR).set(out);
            a.get(args).c(0).aget().set(sub);
            a.block().loop_();
            a.get(i).get(n).ge().br_if(1);
            a.get(sub).get(items).get(i).aget().call(step).tee(r).gget(G_JFAIL).ref_eq().if_();
            a.c(1).i31().get(i).op(Instruction::I64ExtendI32S).call(self.box_int_idx).rcall(wrap);
            a.end();
            a.get(out).get(i).get(r).aset();
            a.bump(i, 1).br(0);
            a.end().end();
            a.list_of(n, out);
            if is_array {
                a.call(self.list_to_array_idx);
            }
            a.ret();
        }

        // 8 field [name, decoder, where it was last, the key it was]. An
        // array has fields too where JSON is JS: its length and its indexes.
        a.end();
        a.get(vt).c(J_OBJ).eq_().if_();
        a.get(val).cast(T_CTOR).sget(T_CTOR, 1).set(items);
        a.get(args).get(items).call(self.jx[JX_FIELD_AT]).tee(i).c(0).ge().if_();
        a.get(items).get(i).aget().set(cur);
        a.else_();
        a.gget(G_JFAIL).set(cur);
        a.end();
        a.else_();
        a.get(vt).c(J_ARR).eq_().if_();
        a.get(val).cast(T_CTOR).sget(T_CTOR, 1).get(args).c(0).aget().call(self.jx[JX_ARR_FIELD]).set(cur);
        a.else_();
        a.gget(G_JFAIL).set(cur);
        a.end();
        a.end();
        a.get(cur).gget(G_JFAIL).ref_eq().if_();
        a.get(args).c(0).aget().gset(G_JERR_B).jfail(E_FIELD, val);
        a.end();
        a.get(args).c(1).aget().get(cur).call(step).tee(r).gget(G_JFAIL).ref_eq().if_();
        a.c(0).i31().get(args).c(0).aget().rcall(wrap);
        a.end();
        a.get(r).ret();

        // 9 index [index, decoder]
        a.end();
        a.get(vt).c(J_ARR).ne().if_().jfail(E_ARRAY, val).end();
        a.get(val).cast(T_CTOR).sget(T_CTOR, 1).set(items);
        a.get(args).c(0).aget().call(self.unbox_int_idx).op(Instruction::I32WrapI64).set(i);
        a.get(i).get(items).alen().op(Instruction::I32GeU).if_();
        a.get(args).c(0).aget().gset(G_JERR_B).jfail(E_INDEX, val);
        a.end();
        a.get(args).c(1).aget().get(items).get(i).aget().call(step).tee(r).gget(G_JFAIL).ref_eq().if_();
        a.c(1).i31().get(args).c(0).aget().rcall(wrap);
        a.end();
        a.get(r).ret();

        // 10 at [names, decoder]: a field within a field, and an error within
        // as many `Field`s as were entered.
        a.end();
        a.get(args).c(0).aget().set(names);
        self.flatten_local(&mut a.f, names, false);
        list_len(&mut a.f, names);
        a.set(n);
        a.get(val).set(cur);
        let unwind = |a: &mut Asm| {
            a.block().loop_();
            a.get(i).eqz().br_if(1);
            a.bump(i, -1);
            a.c(0).i31();
            list_elem(&mut a.f, names, i);
            a.call(wrap).drop_();
            a.br(0);
            a.end().end();
            a.gget(G_JFAIL).ret();
        };
        a.block().loop_();
        a.get(i).get(n).ge().br_if(1);
        list_elem(&mut a.f, names, i);
        a.set(name);
        a.tag_of(cur).c(J_OBJ).eq_().if_i32();
        a.get(cur).cast(T_CTOR).sget(T_CTOR, 1).get(name).call(self.jx[JX_FIND]);
        a.else_().c(-1).end();
        a.tee(k).c(0).lt().if_();
        a.c(E_FIELD).gset(G_JERR_CODE).get(cur).gset(G_JERR_A).get(name).gset(G_JERR_B);
        unwind(&mut a);
        a.end();
        a.get(cur).cast(T_CTOR).sget(T_CTOR, 1).get(k).aget().set(cur);
        a.bump(i, 1).br(0);
        a.end().end();
        a.get(args).c(1).aget().get(cur).call(step).tee(r).gget(G_JFAIL).ref_eq().if_();
        unwind(&mut a);
        a.end();
        a.get(r).ret();

        // 11 keyValuePairs, 12 dict
        for is_dict in [false, true] {
            a.end();
            a.get(vt).c(J_OBJ).ne().if_().jfail(E_OBJECT, val).end();
            a.get(val).cast(T_CTOR).sget(T_CTOR, 1).set(items);
            a.get(items).alen().c(1).shru().set(n);
            a.get(args).c(0).aget().set(sub);
            a.get(n).anew(T_ARR).set(out);
            a.block().loop_();
            a.get(i).get(n).ge().br_if(1);
            a.get(sub).get(items).get(i).c(1).shl().c(1).add().aget();
            a.call(step).tee(r).gget(G_JFAIL).ref_eq().if_();
            a.c(0).i31().get(items).get(i).c(1).shl().aget().rcall(wrap);
            a.end();
            a.get(out).get(i);
            a.get(items).get(i).c(1).shl().aget().get(r).afix(2);
            a.aset();
            a.bump(i, 1).br(0);
            a.end().end();
            a.get(n).if_eq();
            a.list_of(n, out);
            a.else_();
            push_empty_list(&mut a.f);
            a.end();
            if is_dict {
                a.null_of(T_TNODE).call(self.treap_insert_pairs_idx);
            }
            a.ret();
        }

        // 13 maybe: Nothing, whatever went wrong
        a.end();
        a.get(args).c(0).aget().get(val).call(step).tee(r).gget(G_JFAIL).ref_eq().if_();
        a.nullary(1).ret();
        a.end();
        a.c(0).get(r).afix(1).snew(T_CTOR).ret();

        // 14 nullable: `oneOf [ null Nothing, map Just decoder ]`
        a.end();
        a.get(vt).eqz().if_().nullary(1).ret().end();
        a.get(args).c(0).aget().get(val).call(step).tee(r).gget(G_JFAIL).ref_eq().if_();
        a.c(2);
        a.c(E_NULL).i31().get(val).null().afix(3);
        a.call(grab);
        a.afix(2);
        a.afix(1).snew(T_CTOR).gset(G_JERR_A);
        a.c(0).gset(G_JERR_CODE);
        a.gget(G_JFAIL).ret();
        a.end();
        a.c(0).get(r).afix(1).snew(T_CTOR).ret();

        // The function of a `mapN`, given all it is owed at once where there
        // is a call that does so.
        let applies = [self.apply1_idx, self.apply2_idx, self.apply3_idx];
        let mapn = |a: &mut Asm, count: usize| {
            a.end();
            for j in 0..count {
                a.get(args).c(j as i32 + 1).aget().get(val).try_(step, xs[j]);
            }
            a.get(args).c(0).aget();
            let mut j = 0;
            while j < count {
                let take = (count - j).min(3);
                for q in 0..take {
                    a.get(xs[j + q]);
                }
                j += take;
                if j == count {
                    a.rcall(applies[take - 1]);
                } else {
                    a.call(applies[take - 1]);
                }
            }
        };
        mapn(&mut a, 1); // 15 map
        mapn(&mut a, 2); // 16 map2
        mapn(&mut a, 3); // 17 map3

        // 18 andThen [function, decoder]
        a.end();
        a.get(args).c(1).aget().get(val).try_(step, r);
        a.get(args).c(0).aget().get(r).call(self.apply1_idx).get(val).rcall(step);

        // 19 oneOf [decoders]: why each failed is kept until one succeeds
        a.end();
        a.get(args).c(0).aget().set(names);
        self.flatten_local(&mut a.f, names, false);
        list_len(&mut a.f, names);
        a.set(n);
        a.block().loop_();
        a.get(i).get(n).ge().br_if(1);
        list_elem(&mut a.f, names, i);
        a.get(val).call(step).tee(r).gget(G_JFAIL).ref_eq().eqz().if_().get(r).ret().end();
        a.get(out).is_null().if_().get(n).anew(T_ARR).set(out).end();
        a.get(out).get(i).call(grab).aset();
        a.bump(i, 1).br(0);
        a.end().end();
        a.get(out).is_null().if_().c(0).anew(T_ARR).set(out).end();
        a.c(2).get(out).afix(1).snew(T_CTOR).gset(G_JERR_A);
        a.c(0).gset(G_JERR_CODE);
        a.gget(G_JFAIL).ret();

        // 20 succeed
        a.end();
        a.get(args).c(0).aget().ret();

        // 21 fail
        a.end();
        a.get(args).c(0).aget().gset(G_JERR_B).jfail(E_FAIL, val);

        // 22 lazy
        a.end();
        a.get(args).c(0).aget().c(0).i31().call(self.apply1_idx).get(val).rcall(step);

        mapn(&mut a, 4); // 23 map4
        mapn(&mut a, 5); // 24 map5

        // 25 oneOrMore [toValue, decoder]
        a.end();
        a.c(6).get(args).c(1).aget().afix(1).snew(T_CTOR).get(val).try_(step, r);
        list_is_empty(&mut a.f, r);
        a.if_().jfail(E_ONE, val).end();
        // The rest is a list made here, of boxed items: where the program
        // holds such a list unboxed, the decoder has the conversion with it.
        list_tail(&mut a.f, r);
        a.set(sub);
        a.get(args).alen().c(3).ge().if_();
        a.get(args).c(2).aget().get(sub).call(self.apply1_idx).set(sub);
        a.end();
        a.get(args).c(0).aget();
        list_head(&mut a.f, r);
        a.get(sub).rcall(self.apply2_idx);

        mapn(&mut a, 6); // 26 map6
        mapn(&mut a, 7); // 27 map7
        mapn(&mut a, 8); // 28 map8

        a.end();
        a.str("a decoder this runtime does not know").gset(G_JERR_B);
        a.jfail(E_FAIL, val);
        a.finish()
    }

    /// json_err_grab() : the failure there just was as one value: the error
    /// if it is made, or else what it would be made of.
    fn emit_json_err_grab(&self) -> Function {
        let mut a = Asm::new(0);
        a.gget(G_JERR_CODE).eqz().if_().gget(G_JERR_A).ret().end();
        a.gget(G_JERR_CODE).i31().gget(G_JERR_A).gget(G_JERR_B).afix(3);
        a.finish()
    }

    /// json_err_wrap(kind, key) : the failure there just was is one inside a
    /// field (kind 0, of that name) or an item (kind 1, at that index).
    /// Returns `G_JFAIL`, for the caller to return.
    fn emit_json_err_wrap(&self) -> Function {
        let mut a = Asm::new(2);
        a.get(0).i31get().get(1).call(self.jx[JX_GRAB]).afix(2).snew(T_CTOR).gset(G_JERR_A);
        a.c(0).gset(G_JERR_CODE);
        a.gget(G_JFAIL);
        a.finish()
    }

    /// json_err_fix(error) : the `Json.Decode.Error` of what `json_err_grab`
    /// gave, messages written and lists made.
    fn emit_json_err_fix(&self) -> Function {
        let fix = self.jx[JX_FIX];
        let mut a = Asm::new(1);
        let (code, tag, n, i) = (a.i32(), a.i32(), a.i32(), a.i32());
        let (v, b, m) = (a.eq(), a.eq(), a.eq());
        let (p, xs) = (a.arr(), a.arr());
        a.get(0).test(T_ARR).if_();
        a.get(0).cast(T_ARR).set(p);
        a.get(p).c(0).aget().i31get().set(code);
        a.get(p).c(1).aget().set(v);
        a.get(p).c(2).aget().set(b);
        for (c, text) in MESSAGES {
            a.get(code).c(c).eq_().if_().str(text).set(m).end();
        }
        a.get(code).c(E_FAIL).eq_().if_().get(b).set(m).end();
        a.get(code).c(E_FIELD).eq_().if_();
        a.str("Expecting an OBJECT with a field named `").get(b).call(self.str_append_idx);
        a.str("`").call(self.str_append_idx).set(m);
        a.end();
        a.get(code).c(E_INDEX).eq_().if_();
        a.str("Expecting a LONGER array. Need index ").get(b).call(self.str_from_int_idx);
        a.call(self.str_append_idx);
        a.str(" but only see ").call(self.str_append_idx);
        a.get(v).cast(T_CTOR).sget(T_CTOR, 1).alen().i31().call(self.str_from_int_idx);
        a.call(self.str_append_idx);
        a.str(" entries").call(self.str_append_idx).set(m);
        a.end();
        a.c(3).get(m).get(v).afix(2).snew(T_CTOR).ret();
        a.end();
        a.get(0).cast(T_CTOR).sget(T_CTOR, 0).set(tag);
        a.get(0).cast(T_CTOR).sget(T_CTOR, 1).set(p);
        // Field, Index: the error within
        a.get(tag).c(1).le().if_();
        a.get(p).c(1).get(p).c(1).aget().call(fix).aset();
        a.end();
        // OneOf: the errors, still an array
        a.get(tag).c(2).eq_().if_();
        a.get(p).c(0).aget().test(T_ARR).if_();
        a.get(p).c(0).aget().cast(T_ARR).set(xs);
        a.get(xs).alen().set(n);
        a.block().loop_();
        a.get(i).get(n).ge().br_if(1);
        a.get(xs).get(i).get(xs).get(i).aget().call(fix).aset();
        a.bump(i, 1).br(0);
        a.end().end();
        a.get(p).c(0);
        a.get(n).if_eq();
        a.list_of(n, xs);
        a.else_();
        push_empty_list(&mut a.f);
        a.end();
        a.aset();
        a.end();
        a.end();
        a.get(0);
        a.finish()
    }

    /// json_run(decoder, value) : `Json.Decode.decodeValue`.
    pub(super) fn emit_json_run(&self) -> Function {
        let mut a = Asm::new(2);
        let r = a.eq();
        a.get(0).get(1).call(self.jx[JX_STEP]).tee(r).gget(G_JFAIL).ref_eq().if_();
        a.c(1).call(self.jx[JX_GRAB]).call(self.jx[JX_FIX]).afix(1).snew(T_CTOR).set(r);
        a.null().gset(G_JERR_A).null().gset(G_JERR_B);
        a.get(r).ret();
        a.end();
        a.c(0).get(r).afix(1).snew(T_CTOR);
        a.finish()
    }

    /// json_decstr(decoder, text) : `Json.Decode.decodeString`.
    pub(super) fn emit_json_decstr(&self) -> Function {
        let mut a = Asm::new(2);
        let p = a.eq();
        a.get(1).call(self.json_parse_idx).tee(p).cast(T_CTOR).sget(T_CTOR, 0).if_().get(p).ret().end();
        a.get(0).arg(p, 0).rcall(self.json_run_idx);
        a.finish()
    }

    /// json_find(fields, name) : where the value of the field of that name is
    /// among an object's keys and values, or -1.
    fn emit_json_find(&self) -> Function {
        let mut a = Asm::new(2);
        let (n, i, nl, j) = (a.i32(), a.i32(), a.i32(), a.i32());
        let fl = a.arr();
        let (nm, k) = (a.s(), a.s());
        a.get(0).cast(T_ARR).tee(fl).alen().set(n);
        a.get(1).cast(T_STR).tee(nm).alen().set(nl);
        a.block().loop_();
        a.get(i).get(n).ge().br_if(1);
        a.get(fl).get(i).aget().cast(T_STR).tee(k).get(nm).ref_eq().if_();
        a.get(i).c(1).add().ret();
        a.end();
        a.get(k).alen().get(nl).eq_().if_();
        a.c(0).set(j);
        a.block().loop_();
        a.get(j).get(nl).ge().if_().get(i).c(1).add().ret().end();
        a.get(k).get(j).byte().get(nm).get(j).byte().ne().br_if(1);
        a.bump(j, 1).br(0);
        a.end().end();
        a.end();
        a.bump(i, 2).br(0);
        a.end().end();
        a.c(-1);
        a.finish()
    }

    /// json_str_eq(a, b) : whether two strings are the same.
    fn emit_json_str_eq(&self) -> Function {
        let mut a = Asm::new(2);
        let (n, j) = (a.i32(), a.i32());
        let (x, y) = (a.s(), a.s());
        a.get(0).get(1).ref_eq().if_().c(1).ret().end();
        a.get(0).cast(T_STR).tee(x).alen().tee(n);
        a.get(1).cast(T_STR).tee(y).alen().ne().if_().c(0).ret().end();
        a.block().loop_();
        a.get(j).get(n).ge().br_if(1);
        a.get(x).get(j).byte().get(y).get(j).byte().ne().if_().c(0).ret().end();
        a.bump(j, 1).br(0);
        a.end().end();
        a.c(1);
        a.finish()
    }

    /// json_field_at(decoder's parts, fields) : as `json_find` for the name a
    /// `field` decoder has, looking first where it found it in the object
    /// before: the objects one decoder meets are mostly of one shape.
    fn emit_json_field_at(&self) -> Function {
        let mut a = Asm::new(2);
        let (h, i) = (a.i32(), a.i32());
        let k = a.eq();
        let (args, fl) = (a.arr(), a.arr());
        a.get(0).cast(T_ARR).set(args);
        a.get(1).cast(T_ARR).set(fl);
        a.get(args).alen().c(4).lt().if_();
        a.get(1).get(args).c(0).aget().rcall(self.jx[JX_FIND]);
        a.end();
        a.get(args).c(2).aget().i31get().tee(h).get(fl).alen().ltu().if_();
        a.get(fl).get(h).aget().tee(k).get(args).c(3).aget().ref_eq().if_();
        a.get(h).c(1).add().ret();
        a.end();
        a.get(k).get(args).c(0).aget().call(self.jx[JX_STR_EQ]).if_();
        a.get(args).c(3).get(k).aset();
        a.get(h).c(1).add().ret();
        a.end();
        a.end();
        a.get(1).get(args).c(0).aget().call(self.jx[JX_FIND]).tee(i).c(0).gt().if_();
        a.get(args).c(2).get(i).c(1).sub().i31().aset();
        a.get(args).c(3).get(fl).get(i).c(1).sub().aget().aset();
        a.end();
        a.get(i);
        a.finish()
    }

    /// json_arr_field(items, name) : the field of that name an array has as
    /// a JS array does, `length` or an index spelled as a number is, or
    /// `G_JFAIL`.
    fn emit_json_arr_field(&self) -> Function {
        let mut a = Asm::new(2);
        let (n, len, j, d, idx) = (a.i32(), a.i32(), a.i32(), a.i32(), a.i32());
        let items = a.arr();
        let nm = a.s();
        a.get(0).cast(T_ARR).tee(items).alen().set(len);
        a.get(1).str("length").call(self.jx[JX_STR_EQ]).if_().get(len).i31().ret().end();
        a.get(1).cast(T_STR).tee(nm).alen().tee(n).eqz().get(n).c(9).gt().or().if_();
        a.gget(G_JFAIL).ret();
        a.end();
        a.get(n).c(1).gt().get(nm).c(0).byte().c(48).eq_().and().if_().gget(G_JFAIL).ret().end();
        a.block().loop_();
        a.get(j).get(n).ge().br_if(1);
        a.get(nm).get(j).byte().c(48).sub().tee(d).c(10).op(Instruction::I32GeU).if_();
        a.gget(G_JFAIL).ret();
        a.end();
        a.get(idx).c(10).mul().get(d).add().set(idx);
        a.bump(j, 1).br(0);
        a.end().end();
        a.get(idx).get(len).ge().if_().gget(G_JFAIL).ret().end();
        a.get(items).get(idx).aget();
        a.finish()
    }

    // ---- Reading -----------------------------------------------------------

    /// json_push(value) : one more item of what is being read.
    fn emit_json_push(&self) -> Function {
        let mut a = Asm::new(1);
        let (sp, len) = (a.i32(), a.i32());
        let (st, nw) = (a.arr(), a.arr());
        a.gget(G_JSP).set(sp);
        a.gget(G_JSTACK).tee(st).is_null().if_();
        a.c(64).anew(T_ARR).tee(st).gset(G_JSTACK);
        a.else_();
        a.get(sp).get(st).alen().tee(len).ge().if_();
        a.get(len).c(1).shl().anew(T_ARR).tee(nw).c(0).get(st).c(0).get(len).acopy(T_ARR);
        a.get(nw).tee(st).gset(G_JSTACK);
        a.end();
        a.end();
        a.get(st).get(sp).get(0).aset();
        a.get(sp).c(1).add().gset(G_JSP);
        a.finish()
    }

    /// json_plit(letters, count) : the rest of `true`, `false` or `null`,
    /// whose first letter is at jpos: `count` letters, lowest byte first.
    /// Whether they are there; jpos is then past them.
    fn emit_json_plit(&self) -> Function {
        let mut a = Asm::new(2);
        let (p, j) = (a.i32(), a.i32());
        a.gget(1).c(1).add().set(p);
        a.get(p).get(1).add().gget(0).alen().gt().if_().c(1).gset(2).c(0).ret().end();
        a.block().loop_();
        a.get(j).get(1).ge().br_if(1);
        a.gget(0).get(p).get(j).add().byte();
        a.get(0).get(j).c(3).shl().shru().c(255).and();
        a.ne().if_().c(1).gset(2).c(0).ret().end();
        a.bump(j, 1).br(0);
        a.end().end();
        a.get(p).get(1).add().gset(1);
        a.c(1);
        a.finish()
    }

    /// json_pval() : the JSON value at jpos, after any space.
    pub(super) fn emit_json_pval(&self) -> Function {
        let mut a = Asm::new(0);
        let c = a.i32();
        a.call(self.json_skipws_idx);
        json_cur(&mut a.f);
        a.set(c);
        a.get(c).c(34).eq_().if_().rcall(self.json_pstr_idx).end();
        a.get(c).c(123).eq_().if_().rcall(self.json_pobj_idx).end();
        a.get(c).c(91).eq_().if_().rcall(self.json_parr_idx).end();
        a.get(c).c(45).eq_().get(c).c(48).sub().c(10).ltu().or().if_().rcall(self.json_pnum_idx).end();
        let plit = self.jx[JX_PLIT];
        let word = |text: &str| text.bytes().enumerate().fold(0i32, |w, (i, b)| w | (b as i32) << (8 * i));
        a.get(c).c(116).eq_().if_();
        a.c(word("rue")).c(3).call(plit).drop_().gget(G_JTRUE).ret();
        a.end();
        a.get(c).c(102).eq_().if_();
        a.c(word("alse")).c(4).call(plit).drop_().gget(G_JFALSE).ret();
        a.end();
        a.get(c).c(110).eq_().if_();
        a.c(word("ull")).c(3).call(plit).drop_().nullary(0).ret();
        a.end();
        a.c(1).gset(2);
        a.nullary(0);
        a.finish()
    }

    /// What is on the stack above `base` as an array of its own, and the
    /// stack back at `base` and holding on to none of it.
    fn pop_items(a: &mut Asm, base: u32, n: u32, items: u32) {
        a.gget(G_JSP).get(base).sub().tee(n).anew(T_ARR).set(items);
        a.get(items).c(0).gget(G_JSTACK).get(base).get(n).acopy(T_ARR);
        a.gget(G_JSTACK).get(base).null().get(n).op(Instruction::ArrayFill(T_ARR));
        a.get(base).gset(G_JSP);
    }

    /// json_parr() : the array at jpos.
    pub(super) fn emit_json_parr(&self) -> Function {
        let mut a = Asm::new(0);
        let (base, n, c) = (a.i32(), a.i32(), a.i32());
        let v = a.eq();
        let items = a.arr();
        a.bump_global(1, 1);
        a.gget(G_JSP).set(base);
        a.call(self.json_skipws_idx);
        json_cur(&mut a.f);
        a.c(93).eq_().if_();
        a.bump_global(1, 1);
        a.c(J_ARR).c(0).anew(T_ARR).snew(T_CTOR).ret();
        a.end();
        a.block().loop_();
        a.call(self.json_pval_idx).set(v);
        a.gget(2).if_().get(v).ret().end();
        a.get(v).call(self.jx[JX_PUSH]);
        a.call(self.json_skipws_idx);
        json_cur(&mut a.f);
        a.set(c);
        a.bump_global(1, 1);
        a.get(c).c(44).eq_().br_if(0);
        a.get(c).c(93).ne().if_().c(1).gset(2).nullary(0).ret().end();
        a.end().end();
        Self::pop_items(&mut a, base, n, items);
        a.c(J_ARR).get(items).snew(T_CTOR);
        a.finish()
    }

    /// json_pobj() : the object at jpos. A key given twice keeps its first
    /// place and its last value, as it does where an object is a JS object.
    pub(super) fn emit_json_pobj(&self) -> Function {
        let mut a = Asm::new(0);
        let (base, n, c) = (a.i32(), a.i32(), a.i32());
        let v = a.eq();
        let items = a.arr();
        let bad = |a: &mut Asm| {
            a.c(1).gset(2).nullary(0).ret();
        };
        a.bump_global(1, 1);
        a.gget(G_JSP).set(base);
        a.call(self.json_skipws_idx);
        json_cur(&mut a.f);
        a.c(125).eq_().if_();
        a.bump_global(1, 1);
        a.c(J_OBJ).c(0).anew(T_ARR).snew(T_CTOR).ret();
        a.end();
        a.block().loop_();
        a.call(self.json_skipws_idx);
        json_cur(&mut a.f);
        a.c(34).ne().if_();
        bad(&mut a);
        a.end();
        a.call(self.jx[JX_PKEY]).set(v);
        a.gget(2).if_().get(v).ret().end();
        a.get(v).call(self.jx[JX_PUSH]);
        a.call(self.json_skipws_idx);
        json_cur(&mut a.f);
        a.c(58).ne().if_();
        bad(&mut a);
        a.end();
        a.bump_global(1, 1);
        a.call(self.json_pval_idx).set(v);
        a.gget(2).if_().get(v).ret().end();
        a.get(v).call(self.jx[JX_PUSH]);
        a.call(self.json_skipws_idx);
        json_cur(&mut a.f);
        a.set(c);
        a.bump_global(1, 1);
        a.get(c).c(44).eq_().br_if(0);
        a.get(c).c(125).ne().if_();
        bad(&mut a);
        a.end();
        a.end().end();
        Self::pop_items(&mut a, base, n, items);
        a.c(J_OBJ).get(items).call(self.jx[JX_DEDUPE]).cast(T_ARR).snew(T_CTOR);
        a.finish()
    }

    /// json_pkey() : the string at jpos, which is a key: a short plain one is
    /// looked for among those read before, and is then that very string, so
    /// that a thousand objects of one shape have their keys once.
    fn emit_json_pkey(&self) -> Function {
        let mut a = Asm::new(0);
        let (p, i, len, c, h, n, slot, j) =
            (a.i32(), a.i32(), a.i32(), a.i32(), a.i32(), a.i32(), a.i32(), a.i32());
        let made = a.eq();
        let keys = a.arr();
        let (s, cand) = (a.s(), a.s());
        a.gget(0).tee(s).alen().set(len);
        a.gget(1).c(1).add().tee(p).set(i);
        a.block().loop_();
        a.get(i).get(len).ge().if_().rcall(self.json_pstr_idx).end();
        a.get(s).get(i).byte().tee(c).c(34).eq_().br_if(1);
        a.get(c).c(92).eq_().get(c).c(32).lt().or().get(i).get(p).sub().c(24).ge().or().if_();
        a.rcall(self.json_pstr_idx);
        a.end();
        a.get(h).c(31).mul().get(c).add().set(h);
        a.bump(i, 1).br(0);
        a.end().end();
        a.get(i).get(p).sub().set(n);
        a.get(h).get(h).c(7).shru().xor().get(n).xor().c(63).and().set(slot);
        a.gget(G_JKEYS).tee(keys).is_null().if_();
        a.c(64).anew(T_ARR).tee(keys).gset(G_JKEYS);
        a.end();
        a.get(keys).get(slot).aget().test(T_STR).if_();
        a.get(keys).get(slot).aget().cast(T_STR).tee(cand).alen().get(n).eq_().if_();
        a.block().loop_();
        a.get(j).get(n).ge().if_();
        a.get(i).c(1).add().gset(1);
        a.get(cand).ret();
        a.end();
        a.get(cand).get(j).byte().get(s).get(p).get(j).add().byte().ne().br_if(1);
        a.bump(j, 1).br(0);
        a.end().end();
        a.end();
        a.end();
        a.call(self.json_pstr_idx).set(made);
        a.gget(2).eqz().if_().get(keys).get(slot).get(made).aset().end();
        a.get(made);
        a.finish()
    }

    /// json_pnum() : the number at jpos, as JSON spells one (`01`, `1.`, `.5`
    /// and `+1` are not numbers). A whole number of no more than fifteen
    /// digits is counted up here; one with a fraction or an exponent, of as
    /// few digits and a power of ten a double holds exactly, is one division
    /// or multiplication of two exact doubles, which rounds as reading the
    /// text does; anything else the host reads.
    pub(super) fn emit_json_pnum(&self) -> Function {
        let mut a = Asm::new(0);
        let (len, p, start, neg, c, nd, fd, isf, ex, eneg, e10, k) = (
            a.i32(), a.i32(), a.i32(), a.i32(), a.i32(), a.i32(),
            a.i32(), a.i32(), a.i32(), a.i32(), a.i32(), a.i32(),
        );
        let m = a.eq();
        let mant = a.i64();
        let (x, pw) = (a.f64(), a.f64());
        let (s, text) = (a.s(), a.s());
        // The byte at `p`, or -1 past the end.
        let at = |a: &mut Asm| {
            a.get(p).get(len).ge().if_i32().c(-1).else_().get(s).get(p).byte().end();
        };
        let bad = |a: &mut Asm| {
            a.c(1).gset(2).nullary(0).ret();
        };
        // The digits from `p` on, into the mantissa; `count` is told of each.
        let digits = |a: &mut Asm, count: u32| {
            a.block().loop_();
            at(a);
            a.tee(c).c(48).sub().c(10).op(Instruction::I32GeU).br_if(1);
            a.get(mant).c64(10).op(Instruction::I64Mul);
            a.get(c).c(48).sub().op(Instruction::I64ExtendI32U).op(Instruction::I64Add).set(mant);
            a.bump(nd, 1).bump(count, 1).bump(p, 1).br(0);
            a.end().end();
        };
        a.gget(0).tee(s).alen().set(len);
        a.gget(1).tee(start).set(p);
        at(&mut a);
        a.c(45).eq_().if_().c(1).set(neg).bump(p, 1).end();
        at(&mut a);
        a.tee(c).c(48).eq_().if_();
        a.bump(p, 1).bump(nd, 1);
        at(&mut a);
        a.c(48).sub().c(10).ltu().if_();
        bad(&mut a);
        a.end();
        a.else_();
        a.get(c).c(49).sub().c(9).op(Instruction::I32GeU).if_();
        bad(&mut a);
        a.end();
        digits(&mut a, k);
        a.end();
        at(&mut a);
        a.c(46).eq_().if_();
        a.c(1).set(isf).bump(p, 1);
        digits(&mut a, fd);
        a.get(fd).eqz().if_();
        bad(&mut a);
        a.end();
        a.end();
        at(&mut a);
        a.c(32).or().c(101).eq_().if_();
        a.c(1).set(isf).bump(p, 1);
        at(&mut a);
        a.tee(c).c(45).eq_().if_().c(1).set(eneg).bump(p, 1).end();
        a.get(c).c(43).eq_().if_().bump(p, 1).end();
        a.c(0).set(k);
        a.block().loop_();
        at(&mut a);
        a.tee(c).c(48).sub().c(10).op(Instruction::I32GeU).br_if(1);
        a.get(ex).c(100000).lt().if_().get(ex).c(10).mul().get(c).c(48).sub().add().set(ex).end();
        a.bump(k, 1).bump(p, 1).br(0);
        a.end().end();
        a.get(k).eqz().if_();
        bad(&mut a);
        a.end();
        a.end();
        a.get(p).gset(1);

        a.get(nd).c(15).le().if_();
        a.get(isf).eqz().if_();
        // `-0` is the one whole number an Int does not hold.
        a.get(neg).get(mant).op(Instruction::I64Eqz).and().if_().cf(-0.0).snew(T_FLOAT).ret().end();
        a.get(neg).if_().c64(0).get(mant).op(Instruction::I64Sub).set(mant).end();
        a.get(mant).rcall(self.box_int_idx);
        a.end();
        a.get(eneg).if_i32().c(0).get(ex).sub().else_().get(ex).end().get(fd).sub().tee(e10);
        a.c(22).add().c(45).ltu().if_();
        a.get(e10).c(0).lt().if_i32().c(0).get(e10).sub().else_().get(e10).end().set(k);
        a.cf(1.0).set(pw);
        a.block().loop_();
        a.get(k).eqz().br_if(1);
        a.get(pw).cf(10.0).op(Instruction::F64Mul).set(pw);
        a.bump(k, -1).br(0);
        a.end().end();
        a.get(mant).op(Instruction::F64ConvertI64S).set(x);
        a.get(e10).c(0).lt().if_();
        a.get(x).get(pw).op(Instruction::F64Div).set(x);
        a.else_();
        a.get(x).get(pw).op(Instruction::F64Mul).set(x);
        a.end();
        a.get(neg).if_().get(x).op(Instruction::F64Neg).set(x).end();
        a.get(x).snew(T_FLOAT).rcall(self.jx[JX_NUMBER]);
        a.end();
        a.end();

        a.get(p).get(start).sub().anew(T_STR).tee(text);
        a.c(0).get(s).get(start).get(p).get(start).sub().acopy(T_STR);
        a.get(text).call(self.str_to_float_idx).tee(m).cast(T_CTOR).sget(T_CTOR, 0).if_();
        bad(&mut a);
        a.end();
        a.arg(m, 0).rcall(self.jx[JX_NUMBER]);
        a.finish()
    }

    /// json_parse(text) : `Result Error Value` of the JSON a string spells.
    pub(super) fn emit_json_parse(&self) -> Function {
        let mut a = Asm::new(1);
        let v = a.eq();
        a.get(0).cast(T_STR).gset(0);
        a.c(0).gset(1).c(0).gset(2).c(0).gset(G_JSP);
        a.call(self.json_pval_idx).set(v);
        a.call(self.json_skipws_idx);
        a.gget(2).eqz().gget(1).gget(0).alen().ge().and().if_eq();
        a.c(0).get(v).afix(1).snew(T_CTOR);
        a.else_();
        // What was being read is let go of with the stack that held it.
        a.null_of(T_ARR).gset(G_JSTACK);
        a.c(1).c(3).str("This is not valid JSON!").get(0).afix(2).snew(T_CTOR).afix(1).snew(T_CTOR);
        a.end();
        a.null_of(T_STR).gset(0);
        a.finish()
    }

    // ---- Values ------------------------------------------------------------

    /// json_number(float) : the JSON value of a `Float`: the `Int` it is when
    /// it is whole and a double holds every whole number of its size (so
    /// that `1.0` and `1` are one value, as they are one JS number), itself
    /// otherwise.
    fn emit_json_number(&self) -> Function {
        let mut a = Asm::new(1);
        let x = a.f64();
        a.get(0).cast(T_FLOAT).sget(T_FLOAT, 0).tee(x).get(x).op(Instruction::F64Trunc).op(Instruction::F64Eq);
        a.get(x).op(Instruction::F64Abs).cf(9007199254740992.0).op(Instruction::F64Lt).and();
        a.get(x).op(Instruction::I64ReinterpretF64).c64(i64::MIN).op(Instruction::I64Ne).and().if_();
        a.get(x).op(Instruction::I64TruncSatF64S).rcall(self.box_int_idx);
        a.end();
        a.get(0);
        a.finish()
    }

    /// json_dedupe(fields) : an object's keys and values with each key once:
    /// where it first stood, with the value given last. The array is the
    /// caller's own and is written over; one that had nothing twice is
    /// returned as it is. Few fields are told apart by a bit each of sixty
    /// four (two keys of one bit are compared), many by a table.
    fn emit_json_dedupe(&self) -> Function {
        let str_eq = self.jx[JX_STR_EQ];
        let mut a = Asm::new(1);
        let (n, i, out, j, found, h, size, kl, e) =
            (a.i32(), a.i32(), a.i32(), a.i32(), a.i32(), a.i32(), a.i32(), a.i32(), a.i32());
        let tab = a.eq();
        let (mask, bit) = (a.i64(), a.i64());
        let (fl, nw) = (a.arr(), a.arr());
        let k = a.s();
        a.get(0).cast(T_ARR).tee(fl).alen().tee(n).c(2).le().if_().get(0).ret().end();
        // Field `i` is one seen at `found`, or (-1) one not seen.
        let place = |a: &mut Asm, hashed: bool| {
            a.get(found).c(0).ge().if_();
            a.get(fl).get(found).c(1).add().get(fl).get(i).c(1).add().aget().aset();
            a.else_();
            a.get(out).get(i).ne().if_();
            a.get(fl).get(out).get(k).aset();
            a.get(fl).get(out).c(1).add().get(fl).get(i).c(1).add().aget().aset();
            a.end();
            if hashed {
                a.get(tab).cast(T_ARRC).get(h).get(out).c(1).shru().c(1).add();
                a.op(Instruction::ArraySet(T_ARRC));
            }
            a.bump(out, 2);
            a.end();
        };
        a.get(n).c(64).le().if_();
        a.block().loop_();
        a.get(i).get(n).ge().br_if(1);
        a.get(fl).get(i).aget().cast(T_STR).tee(k).alen().tee(kl).if_i32();
        a.get(k).c(0).byte().c(31).mul().get(k).get(kl).c(1).sub().byte().c(17).mul().add();
        a.else_().c(0).end();
        a.get(kl).c(7).mul().add().c(63).and().set(h);
        a.c64(1).get(h).op(Instruction::I64ExtendI32U).op(Instruction::I64Shl).set(bit);
        a.c(-1).set(found);
        a.get(mask).get(bit).op(Instruction::I64And).op(Instruction::I64Eqz).eqz().if_();
        a.c(0).set(j);
        a.block().loop_();
        a.get(j).get(out).ge().br_if(1);
        a.get(fl).get(j).aget().get(k).call(str_eq).if_().get(j).set(found).br(2).end();
        a.bump(j, 2).br(0);
        a.end().end();
        a.end();
        a.get(mask).get(bit).op(Instruction::I64Or).set(mask);
        place(&mut a, false);
        a.bump(i, 2).br(0);
        a.end().end();
        a.else_();
        a.c(128).set(size);
        a.block().loop_();
        a.get(size).get(n).ge().br_if(1);
        a.get(size).c(1).shl().set(size);
        a.br(0);
        a.end().end();
        a.get(size).anew(T_ARRC).set(tab);
        a.block().loop_();
        a.get(i).get(n).ge().br_if(1);
        a.get(fl).get(i).aget().cast(T_STR).tee(k).alen().set(kl);
        a.c(0x811c9dc5u32 as i32).set(h);
        a.c(0).set(j);
        a.block().loop_();
        a.get(j).get(kl).ge().br_if(1);
        a.get(h).get(k).get(j).byte().xor().c(16777619).mul().set(h);
        a.bump(j, 1).br(0);
        a.end().end();
        a.get(h).get(size).c(1).sub().and().set(h);
        a.c(-1).set(found);
        a.block().loop_();
        a.get(tab).cast(T_ARRC).get(h).op(Instruction::ArrayGet(T_ARRC)).tee(e).eqz().br_if(1);
        a.get(fl).get(e).c(1).sub().c(1).shl().aget().get(k).call(str_eq).if_();
        a.get(e).c(1).sub().c(1).shl().set(found).br(2);
        a.end();
        a.get(h).c(1).add().get(size).c(1).sub().and().set(h);
        a.br(0);
        a.end().end();
        place(&mut a, true);
        a.bump(i, 2).br(0);
        a.end().end();
        a.end();
        a.get(out).get(n).eq_().if_().get(0).ret().end();
        a.get(out).anew(T_ARR).tee(nw).c(0).get(fl).c(0).get(out).acopy(T_ARR);
        a.get(nw);
        a.finish()
    }

    /// json_obj_eq(fields, fields) : whether two objects have the same keys
    /// with the same values, in whichever order.
    fn emit_json_obj_eq(&self) -> Function {
        let mut a = Asm::new(2);
        let (n, i, j) = (a.i32(), a.i32(), a.i32());
        let (x, y) = (a.arr(), a.arr());
        a.get(0).cast(T_ARR).tee(x).alen().tee(n);
        a.get(1).cast(T_ARR).tee(y).alen().ne().if_().c(0).ret().end();
        a.block().loop_();
        a.get(i).get(n).ge().br_if(1);
        a.get(y).get(x).get(i).aget().call(self.jx[JX_FIND]).tee(j).c(0).lt().if_().c(0).ret().end();
        a.get(x).get(i).c(1).add().aget().get(y).get(j).aget().call(self.val_eq_idx).i31get().eqz().if_();
        a.c(0).ret();
        a.end();
        a.bump(i, 2).br(0);
        a.end().end();
        a.c(1);
        a.finish()
    }

    /// json_arr_of_list(values) : the JSON array of a list of JSON values.
    fn emit_json_arr_of_list(&self) -> Function {
        let mut a = Asm::new(1);
        let n = a.i32();
        let out = a.arr();
        widen_scalar_locals(&self.scalar_widen_idx, self.soa_widen_idx, 0, &mut a.f);
        self.flatten_local(&mut a.f, 0, false);
        list_len(&mut a.f, 0);
        a.tee(n).anew(T_ARR).set(out);
        a.get(n).if_();
        a.get(out).c(0);
        list_data(&mut a.f, 0);
        list_start(&mut a.f, 0);
        a.get(n).acopy(T_ARR);
        a.end();
        a.c(J_ARR).get(out).snew(T_CTOR);
        a.finish()
    }

    /// json_arr_map(encode, items) : `Json.Encode.list`: the array of what
    /// `encode` makes of each, with no list of them in between.
    fn emit_json_arr_map(&self) -> Function {
        let mut a = Asm::new(2);
        let (n, i) = (a.i32(), a.i32());
        let out = a.arr();
        widen_scalar_locals(&self.scalar_widen_idx, self.soa_widen_idx, 1, &mut a.f);
        self.flatten_local(&mut a.f, 1, false);
        list_len(&mut a.f, 1);
        a.tee(n).anew(T_ARR).set(out);
        a.block().loop_();
        a.get(i).get(n).ge().br_if(1);
        a.get(out).get(i).get(0);
        list_elem(&mut a.f, 1, i);
        a.call(self.apply1_idx).aset();
        a.bump(i, 1).br(0);
        a.end().end();
        a.c(J_ARR).get(out).snew(T_CTOR);
        a.finish()
    }

    /// json_obj_of_list(pairs) : `Json.Encode.object`.
    fn emit_json_obj_of_list(&self) -> Function {
        let mut a = Asm::new(1);
        let (n, i) = (a.i32(), a.i32());
        let (out, pair) = (a.arr(), a.arr());
        widen_scalar_locals(&self.scalar_widen_idx, self.soa_widen_idx, 0, &mut a.f);
        self.flatten_local(&mut a.f, 0, false);
        list_len(&mut a.f, 0);
        a.tee(n).c(1).shl().anew(T_ARR).set(out);
        a.block().loop_();
        a.get(i).get(n).ge().br_if(1);
        list_elem(&mut a.f, 0, i);
        a.cast(T_ARR).set(pair);
        a.get(out).get(i).c(1).shl().get(pair).c(0).aget().aset();
        a.get(out).get(i).c(1).shl().c(1).add().get(pair).c(1).aget().aset();
        a.bump(i, 1).br(0);
        a.end().end();
        a.c(J_OBJ).get(out).call(self.jx[JX_DEDUPE]).cast(T_ARR).snew(T_CTOR);
        a.finish()
    }

    // ---- Writing -----------------------------------------------------------

    /// json_write(sb, value, gap, prefix) : the JSON text of a value, as
    /// `JSON.stringify(value, null, gap)` spells it, onto a buffer.
    pub(super) fn emit_json_write(&self) -> Function {
        let mut a = Asm::new(4);
        let (sb, v, gap, prefix) = (0, 1, 2, 3);
        let (tag, compact, n, i, ob) = (a.i32(), a.i32(), a.i32(), a.i32(), a.i32());
        let child = a.eq();
        let n64 = a.i64();
        let x = a.f64();
        let items = a.arr();
        let push = |a: &mut Asm, byte: i32| {
            a.get(sb).c(byte).call(self.sb_push_byte_idx);
        };
        a.get(v).test(T_STR).if_().get(sb).get(v).call(self.sb_escape_idx).ret().end();
        a.get(v).test_i31().get(v).test(T_INT).or().if_();
        a.get(v).call(self.unbox_int_idx).tee(n64).c64(-(1 << 53)).op(Instruction::I64GtS);
        a.get(n64).c64(1 << 53).op(Instruction::I64LtS).and().if_();
        a.get(sb).get(v).call(self.sb_push_int_idx);
        a.else_();
        // An Int past what a JS number counts by ones is written as the
        // number JS would have had.
        a.get(sb).get(n64).op(Instruction::F64ConvertI64S).snew(T_FLOAT).call(self.str_from_float_idx);
        a.call(self.sb_push_str_idx);
        a.end();
        a.ret();
        a.end();
        a.get(v).test(T_FLOAT).if_();
        a.get(v).cast(T_FLOAT).sget(T_FLOAT, 0).tee(x).get(x).op(Instruction::F64Sub).cf(0.0).op(Instruction::F64Eq);
        a.if_eq().get(v).call(self.str_from_float_idx).else_().str("null").end().set(child);
        a.get(sb).get(child).call(self.sb_push_str_idx).ret();
        a.end();
        a.tag_of(v).set(tag);
        a.get(tag).c(1).eq_().if_();
        a.arg(v, 0).i31get().if_eq().str("true").else_().str("false").end().set(child);
        a.get(sb).get(child).call(self.sb_push_str_idx).ret();
        a.end();
        a.get(tag).c(J_OBJ).eq_().tee(ob).get(tag).c(J_ARR).eq_().or().eqz().if_();
        a.get(sb).str("null").call(self.sb_push_str_idx).ret();
        a.end();
        a.get(v).cast(T_CTOR).sget(T_CTOR, 1).tee(items).alen().set(n);
        a.get(gap).cast(T_STR).alen().eqz().set(compact);
        a.get(sb).c(123).c(91).get(ob).op(Instruction::Select).call(self.sb_push_byte_idx);
        a.get(n).if_();
        a.get(compact).if_eq().get(prefix).else_();
        a.get(prefix).get(gap).call(self.str_append_idx);
        a.end().set(child);
        a.block().loop_();
        a.get(i).get(n).ge().br_if(1);
        a.get(i).if_();
        push(&mut a, 44);
        a.end();
        a.get(compact).eqz().if_();
        push(&mut a, 10);
        a.get(sb).get(child).call(self.sb_push_str_idx);
        a.end();
        a.get(ob).if_();
        a.get(sb).get(items).get(i).aget().call(self.sb_escape_idx);
        push(&mut a, 58);
        a.get(compact).eqz().if_();
        push(&mut a, 32);
        a.end();
        a.bump(i, 1);
        a.end();
        a.get(sb).get(items).get(i).aget().get(gap).get(child).call(self.json_write_idx);
        a.bump(i, 1).br(0);
        a.end().end();
        a.get(compact).eqz().if_();
        push(&mut a, 10);
        a.get(sb).get(prefix).call(self.sb_push_str_idx);
        a.end();
        a.end();
        a.get(sb).c(125).c(93).get(ob).op(Instruction::Select).call(self.sb_push_byte_idx);
        a.finish()
    }

    // ---- Errors as text ----------------------------------------------------

    /// json_indent(text) : every line of it but the first four spaces in.
    fn emit_json_indent(&self) -> Function {
        let mut a = Asm::new(1);
        let (n, i, lines, w, c) = (a.i32(), a.i32(), a.i32(), a.i32(), a.i32());
        let (s, out) = (a.s(), a.s());
        a.get(0).cast(T_STR).tee(s).alen().set(n);
        a.block().loop_();
        a.get(i).get(n).ge().br_if(1);
        a.get(s).get(i).byte().c(10).eq_().get(lines).add().set(lines);
        a.bump(i, 1).br(0);
        a.end().end();
        a.get(lines).eqz().if_().get(0).ret().end();
        a.get(n).get(lines).c(2).shl().add().anew(T_STR).set(out);
        a.c(0).set(i);
        a.block().loop_();
        a.get(i).get(n).ge().br_if(1);
        a.get(out).get(w).get(s).get(i).byte().tee(c).op(Instruction::ArraySet(T_STR));
        a.bump(w, 1);
        a.get(c).c(10).eq_().if_();
        a.get(out).get(w).c(32).c(4).op(Instruction::ArrayFill(T_STR));
        a.bump(w, 4);
        a.end();
        a.bump(i, 1).br(0);
        a.end().end();
        a.get(out);
        a.finish()
    }

    /// json_err_str(error, path) : `Json.Decode.errorToString`, at the path
    /// the fields and indexes passed on the way down make (`.a[1]['b c']`).
    fn emit_json_err_str(&self) -> Function {
        let me = self.jx[JX_ERR_STR];
        let app = self.str_append_idx;
        let mut a = Asm::new(2);
        let (err, path) = (0, 1);
        let (tag, n, i, simple, c, top) = (a.i32(), a.i32(), a.i32(), a.i32(), a.i32(), a.i32());
        let (acc, errs) = (a.eq(), a.eq());
        let f = a.s();
        a.get(err).cast(T_CTOR).sget(T_CTOR, 0).set(tag);
        a.get(path).cast(T_STR).alen().eqz().set(top);

        // Field name error: `.name`, or `['name']` where a name is not letters
        // and digits after a letter.
        a.get(tag).eqz().if_();
        a.arg(err, 0).cast(T_STR).tee(f).alen().tee(n).if_i32();
        a.get(f).c(0).byte().c(32).or().c(97).sub().c(26).ltu();
        a.else_().c(0).end().set(simple);
        a.c(1).set(i);
        a.block().loop_();
        a.get(i).get(n).ge().br_if(1);
        a.get(f).get(i).byte().tee(c).c(32).or().c(97).sub().c(26).ltu();
        a.get(c).c(48).sub().c(10).ltu().or().eqz().if_().c(0).set(simple).end();
        a.bump(i, 1).br(0);
        a.end().end();
        a.arg(err, 1).get(path);
        a.get(simple).if_eq();
        a.str(".").get(f).call(app);
        a.else_();
        a.str("['").get(f).call(app).str("']").call(app);
        a.end();
        a.call(app).rcall(me);
        a.end();

        // Index i error
        a.get(tag).c(1).eq_().if_();
        a.arg(err, 1).get(path);
        a.str("[").arg(err, 0).call(self.str_from_int_idx).call(app).str("]").call(app);
        a.call(app).rcall(me);
        a.end();

        // OneOf errors
        a.get(tag).c(2).eq_().if_();
        a.arg(err, 0).set(errs);
        self.flatten_local(&mut a.f, errs, false);
        list_len(&mut a.f, errs);
        a.tee(n).eqz().if_();
        a.str("Ran into a Json.Decode.oneOf with no possibilities");
        a.get(top).if_eq().str("!").else_().str(" at json").get(path).call(app).end();
        a.call(app).ret();
        a.end();
        a.get(n).c(1).eq_().if_();
        a.c(0).set(i);
        list_elem(&mut a.f, errs, i);
        a.get(path).rcall(me);
        a.end();
        a.get(top).if_eq();
        a.str("Json.Decode.oneOf");
        a.else_();
        a.str("The Json.Decode.oneOf at json").get(path).call(app);
        a.end();
        a.str(" failed in the following ").call(app);
        a.get(n).i31().call(self.str_from_int_idx).call(app);
        a.str(" ways:").call(app).set(acc);
        a.c(0).set(i);
        a.block().loop_();
        a.get(i).get(n).ge().br_if(1);
        a.get(acc).str("\n\n\n\n(").call(app);
        a.get(i).c(1).add().i31().call(self.str_from_int_idx).call(app);
        a.str(") ").call(app);
        list_elem(&mut a.f, errs, i);
        a.str("").call(me).call(self.jx[JX_INDENT]).call(app).set(acc);
        a.bump(i, 1).br(0);
        a.end().end();
        a.get(acc).ret();
        a.end();

        // Failure message value
        a.get(top).if_eq();
        a.str("Problem with the given value:\n\n");
        a.else_();
        a.str("Problem with the value at json").get(path).call(app).str(":\n\n    ").call(app);
        a.end();
        a.arg(err, 1).str("    ").str("").call(self.json_enc_idx).call(self.jx[JX_INDENT]).call(app);
        a.str("\n\n").call(app);
        a.arg(err, 0).call(app);
        a.finish()
    }

    /// json_err_to_string(error) : `Json.Decode.errorToString`.
    pub(super) fn emit_json_err_to_string(&self) -> Function {
        let mut a = Asm::new(1);
        a.get(0).str("").rcall(self.jx[JX_ERR_STR]);
        a.finish()
    }

    /// `Debug.toString` of a JSON value, as the JavaScript runtime prints the
    /// JS value it has there: an object as a record with its fields in
    /// order of name, an array as a record of its indexes, `null` as
    /// `<internal>`. `me` is this function, `escape` the one that quotes.
    pub(super) fn emit_json_debug(&self, me: u32, escape: u32) -> Function {
        let app = self.str_append_idx;
        let mut a = Asm::new(1);
        let (tag, n, i, j, m, ob) = (a.i32(), a.i32(), a.i32(), a.i32(), a.i32(), a.i32());
        let (acc, t) = (a.eq(), a.eq());
        let (items, sorted) = (a.arr(), a.arr());
        a.get(0).test(T_STR).if_();
        a.str("\"").get(0).c(0).i31().call(escape).call(app).str("\"").rcall(app);
        a.end();
        a.get(0).test_i31().get(0).test(T_INT).or().if_().get(0).rcall(self.str_from_int_idx).end();
        a.get(0).test(T_FLOAT).if_().get(0).rcall(self.str_from_float_idx).end();
        a.tag_of(0).set(tag);
        a.get(tag).c(1).eq_().if_();
        a.arg(0, 0).i31get().if_eq().str("True").else_().str("False").end().ret();
        a.end();
        a.get(tag).c(J_OBJ).eq_().tee(ob).get(tag).c(J_ARR).eq_().or().eqz().if_();
        a.str("<internal>").ret();
        a.end();
        a.get(0).cast(T_CTOR).sget(T_CTOR, 1).tee(items).alen().tee(n).eqz().if_().str("{}").ret().end();
        a.get(ob).if_();
        // The fields by name: a copy, sorted by taking the least each time.
        a.get(n).anew(T_ARR).tee(sorted).c(0).get(items).c(0).get(n).acopy(T_ARR);
        a.get(sorted).set(items);
        a.block().loop_();
        a.get(i).get(n).ge().br_if(1);
        a.get(i).set(m);
        a.get(i).c(2).add().set(j);
        a.block().loop_();
        a.get(j).get(n).ge().br_if(1);
        a.get(items).get(j).aget().get(items).get(m).aget().call(self.val_compare_idx).c(0).lt().if_();
        a.get(j).set(m);
        a.end();
        a.bump(j, 2).br(0);
        a.end().end();
        a.get(m).get(i).ne().if_();
        for d in 0..2 {
            a.get(items).get(i).c(d).add().aget().set(t);
            a.get(items).get(i).c(d).add().get(items).get(m).c(d).add().aget().aset();
            a.get(items).get(m).c(d).add().get(t).aset();
        }
        a.end();
        a.bump(i, 2).br(0);
        a.end().end();
        a.end();
        a.str("{ ").set(acc);
        a.c(0).set(i);
        a.block().loop_();
        a.get(i).get(n).ge().br_if(1);
        a.get(i).if_().get(acc).str(", ").call(app).set(acc).end();
        a.get(acc);
        a.get(ob).if_eq();
        a.get(items).get(i).aget();
        a.bump(i, 1);
        a.else_();
        a.get(i).i31().call(self.str_from_int_idx);
        a.end();
        a.call(app).str(" = ").call(app);
        a.get(items).get(i).aget().call(me).call(app).set(acc);
        a.bump(i, 1).br(0);
        a.end().end();
        a.get(acc).str(" }").call(app);
        a.finish()
    }
}

impl Asm {
    /// `global += n`.
    fn bump_global(&mut self, g: u32, n: i32) -> &mut Self {
        self.gget(g).c(n).add().gset(g)
    }
}
