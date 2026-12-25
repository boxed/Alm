// alm runtime kernel — the subset of Elm's Kernel/*.js that alm's
// built-in modules need.

// CURRIED FUNCTION HELPERS

function F(arity, fun, wrapper) { wrapper.a = arity; wrapper.f = fun; return wrapper; }
function F2(fun) { return F(2, fun, function (a) { return function (b) { return fun(a, b); }; }); }
function F3(fun) { return F(3, fun, function (a) { return function (b) { return function (c) { return fun(a, b, c); }; }; }); }
function F4(fun) { return F(4, fun, function (a) { return function (b) { return function (c) { return function (d) { return fun(a, b, c, d); }; }; }; }); }
function F5(fun) { return F(5, fun, function (a) { return function (b) { return function (c) { return function (d) { return function (e) { return fun(a, b, c, d, e); }; }; }; }; }); }
function F6(fun) { return F(6, fun, function (a) { return function (b) { return function (c) { return function (d) { return function (e) { return function (f) { return fun(a, b, c, d, e, f); }; }; }; }; }; }); }
function F7(fun) { return F(7, fun, function (a) { return function (b) { return function (c) { return function (d) { return function (e) { return function (f) { return function (g) { return fun(a, b, c, d, e, f, g); }; }; }; }; }; }; }); }
// Generic builders for arities above 7 (record aliases can have dozens
// of fields). F8..F24 and A8..A24 are emitted by the code generator.
function _Fn(arity, fun) {
    function curried(args) {
        return function (x) {
            var next = args.concat([x]);
            return next.length === arity ? fun.apply(null, next) : curried(next);
        };
    }
    var wrapper = curried([]);
    wrapper.a = arity;
    wrapper.f = fun;
    return wrapper;
}
// Record type-alias constructors used as first-class values (e.g. `map Point xs`)
// must be a single shared function so `(==)` on values built from them matches
// elm (elm emits one top-level constructor; a fresh closure per use would make
// two equal records compare unequal). Memoize by the comma-joined field list.
var _Record_ctorCache = {};
function _Record_ctor(fieldsCsv) {
    var cached = _Record_ctorCache[fieldsCsv];
    if (cached !== undefined) { return cached; }
    var fields = fieldsCsv.length === 0 ? [] : fieldsCsv.split(',');
    var n = fields.length;
    var fn = _Fn(n, function () {
        var rec = {};
        for (var i = 0; i < n; i++) { rec[fields[i]] = arguments[i]; }
        return rec;
    });
    _Record_ctorCache[fieldsCsv] = fn;
    return fn;
}
function _An(f, args) {
    if (f.a === args.length) { return f.f.apply(null, args); }
    var result = f;
    for (var i = 0; i < args.length; i++) { result = result(args[i]); }
    return result;
}
function A2(f, a, b) { return f.a === 2 ? f.f(a, b) : f(a)(b); }
function A3(f, a, b, c) { return f.a === 3 ? f.f(a, b, c) : f(a)(b)(c); }
function A4(f, a, b, c, d) { return f.a === 4 ? f.f(a, b, c, d) : f(a)(b)(c)(d); }
function A5(f, a, b, c, d, e) { return f.a === 5 ? f.f(a, b, c, d, e) : f(a)(b)(c)(d)(e); }
function A6(f, a, b, c, d, e, g) { return f.a === 6 ? f.f(a, b, c, d, e, g) : f(a)(b)(c)(d)(e)(g); }
function A7(f, a, b, c, d, e, g, h) { return f.a === 7 ? f.f(a, b, c, d, e, g, h) : f(a)(b)(c)(d)(e)(g)(h); }

// UNIT AND TUPLES

var _Utils_Tuple0 = { $: '#0' };

// LISTS — an unrolled linked list: a spine of chunks, each a dense array of up
// to `_List_LIMIT` elements. `cons` prepends a singleton chunk (O(1), immutable,
// no cons-after-tail copy), while bulk builders (fromArray/map/filter/range/...)
// pack dense chunks so iteration runs contiguously through memory — most of a
// vector's speed without a vector's O(n) cons. Chunk boundaries are NOT part of a
// list's identity: equality, ordering and pattern matching compare the logical
// element sequence, so `[1,2,3]` built by cons and by fromArray are equal.
// A chunk node is `{ $: '::', d: <Array>, o: <first live index>, b: <tail> }`
// with the invariant `o < d.length` (no empty chunks); `d` is never mutated once
// the node is observable. Nil is `{ $: '[]' }`.

var _List_LIMIT = 8192;
// `o` is there so that a cursor (see `_List_at`) reads its index off any list.
var _List_Nil = { $: '[]', o: 0 };
// cons prepends into the head chunk's front slack IN PLACE when this list owns
// the frontmost slot (`d.hd` tracks it), so a run of conses shares one backing
// — amortized O(1) allocation, one chunk per up-to-_List_LIMIT elements, rather
// than an allocation per element. A cons onto a tail view (or a full/foreign
// chunk) can't reuse the slack (it would clobber another list's element), so it
// starts a fresh chunk — no O(n) copy either. Chunks grow geometrically.
function _List_Cons(hd, tl) {
    if (tl.$ === '::') {
        var d = tl.d, o = tl.o;
        if (o > 0 && d.hd === o) {
            d[o - 1] = hd;
            d.hd = o - 1;
            return { $: '::', d: d, o: o - 1, b: tl.b };
        }
    }
    var prev = tl.$ === '::' ? tl.d.length - tl.o : 0;
    var cap = prev < 4 ? 8 : prev * 2;
    if (cap > _List_LIMIT) { cap = _List_LIMIT; }
    var nd = new Array(cap);
    nd[cap - 1] = hd;
    nd.hd = cap - 1;
    return { $: '::', d: nd, o: cap - 1, b: tl };
}
function _List_head(xs) { return xs.d[xs.o]; }
function _List_tail(xs) {
    var o = xs.o + 1;
    return o < xs.d.length ? { $: '::', d: xs.d, o: o, b: xs.b } : xs.b;
}
// Generated code walks a list with a cursor: a chunk `n` and an index `o` into
// it, standing for the list that starts at `n.d[o]` (the empty list is
// `_List_Nil` at 0). Stepping a cursor allocates nothing; these two make the
// list a cursor stands for, and the tail of it, when one is wanted as a value.
function _List_at(n, o) { return n.o === o ? n : { $: '::', d: n.d, o: o, b: n.b }; }
function _List_tailAt(n, o) {
    return ++o < n.d.length ? { $: '::', d: n.d, o: o, b: n.b } : n.b;
}
// Build a list from `arr`, ending in `tail`. A bulk build makes ONE dense chunk
// over the whole array — no size cap, because the _List_LIMIT cap only bounds
// the geometric growth of the in-place `cons` path (amortization); a bulk chunk
// is never consed into (its `o` is 0 with no `.hd`), so an arbitrarily large
// dense chunk is safe and iterates contiguously. `arr` is reused directly —
// safe because `_List_toArray` always hands back a copy. Slicing large arrays
// into _List_LIMIT chunks here just double-copied every element for no benefit.
function _List_fromArrayOnto(arr, tail) {
    if (arr.length === 0) { return tail; }
    return { $: '::', d: arr, o: 0, b: tail };
}
function _List_fromArray(arr) { return _List_fromArrayOnto(arr, _List_Nil); }
function _List_toArray(xs) {
    if (xs.$ !== '::') { return []; }
    // Single dense chunk: copy it out directly. Callers such as `List.sort`
    // mutate the result in place, so never return the shared backing.
    if (xs.b.$ === '[]') { return xs.o === 0 ? xs.d.slice() : xs.d.slice(xs.o); }
    var out = [];
    for (; xs.$ === '::'; xs = xs.b) {
        var d = xs.d;
        for (var i = xs.o, n = d.length; i < n; i++) { out.push(d[i]); }
    }
    return out;
}

// CHAR — a Char is a `String` object, so that `Debug.toString` (and
// `instanceof String`) can tell it from a string of one character. There is
// one object for each Char, made the first time it is asked for: a scanner
// that takes a string apart a character at a time allocates nothing for the
// characters, and two Chars are equal exactly when they are the same object,
// so `==` on them is `===`. Every Char is made here.
//
// A method called on such an object (`charCodeAt`, `valueOf`, `toUpperCase`)
// is a call the engine does not see through, so what the kernels ask of a
// Char is kept on it as plain fields: `s` its text, `c` what `Char.toCode`
// answers, `u` and `l` its upper and lower case once they have been asked for.
var _Utils_chrAscii = new Array(128);
var _Utils_chrOther = new Map();
function _Utils_chrMake(c) {
    var made = new String(c);
    var code = c.charCodeAt(0);
    made.s = c;
    // As elm/core's `_Char_toCode`: NaN for a high surrogate on its own.
    made.c = 0xD800 <= code && code <= 0xDBFF
        ? (code - 0xD800) * 0x400 + c.charCodeAt(1) - 0xDC00 + 0x10000
        : code;
    made.u = made.l = null;
    return made;
}
function _Utils_chr(c) {
    if (c.length === 1) {
        var code = c.charCodeAt(0);
        if (code < 128) { return _Utils_chrAscii[code] || (_Utils_chrAscii[code] = _Utils_chrMake(c)); }
    }
    c = '' + c;
    var known = _Utils_chrOther.get(c);
    if (known === undefined) { _Utils_chrOther.set(c, known = _Utils_chrMake(c)); }
    return known;
}

// EQUALITY — structural, like _Utils_eq

function _Utils_eq(x, y) {
    // Cap JS recursion depth (~100) and defer deeper subtrees onto an explicit
    // stack, so equality on a long list spine (or deep structure) can't blow the
    // call stack — same technique as elm's runtime.
    var stack = [];
    var isEqual = _Utils_eqHelp(x, y, 0, stack);
    var pair;
    while (isEqual && (pair = stack.pop())) {
        isEqual = _Utils_eqHelp(pair.a, pair.b, 0, stack);
    }
    return isEqual;
}
function _Utils_eqHelp(x, y, depth, stack) {
    if (x === y) { return true; }
    // A `y === undefined` here means x has a field/index that y lacks (a shape
    // mismatch, e.g. comparing a non-empty array-backed Dict with Dict.empty):
    // they are unequal — guard so we don't recurse into `undefined` and throw.
    if (typeof x !== 'object' || x === null || y === null || y === undefined) { return false; }
    // Boxed chars compare by value: two `new String('a')` are equal.
    if (x instanceof String) { return x.valueOf() === y.valueOf(); }
    // Json decoders are opaque closures in alm. elm represents them as data and
    // compares structurally; `Json.succeed a == Json.succeed b` iff `a == b`.
    // Compare `succeed` decoders by their value; others by identity (the `run`
    // closures are functions, which are otherwise incomparable).
    if (x.$ === 'Decoder' || y.$ === 'Decoder') {
        if (!y || x.$ !== 'Decoder' || y.$ !== 'Decoder') { return false; }
        if (x.succeed && y.succeed) { return _Utils_eqHelp(x.value, y.value, depth + 1, stack); }
        return x.run === y.run;
    }
    // Lists compare by logical element sequence — chunk boundaries are not part
    // of a list's identity, so two equal lists may be chunked differently.
    if (x.$ === '::' || x.$ === '[]') {
        if (y.$ !== '::' && y.$ !== '[]') { return false; }
        var exi = x.$ === '::' ? x.o : 0;
        var eyi = y.$ === '::' ? y.o : 0;
        while (x.$ === '::' && y.$ === '::') {
            if (!_Utils_eqHelp(x.d[exi], y.d[eyi], depth + 1, stack)) { return false; }
            if (++exi >= x.d.length) { x = x.b; exi = x.$ === '::' ? x.o : 0; }
            if (++eyi >= y.d.length) { y = y.b; eyi = y.$ === '::' ? y.o : 0; }
        }
        return x.$ === '[]' && y.$ === '[]';
    }
    if (depth > 100) {
        stack.push({ $: '#2', a: x, b: y });
        return true;
    }
    // Dict/Set are red-black trees: two trees with identical contents can have
    // different shapes, so structural field comparison would wrongly disagree.
    // Compare by their canonical sorted list instead (as elm's kernel does).
    if (x.$ === 'Set_elm_builtin') {
        x = $Set$toList(x); y = $Set$toList(y);
    } else if (x.$ === 'RBNode_elm_builtin' || x.$ === 'RBEmpty_elm_builtin') {
        x = $Dict$toList(x); y = $Dict$toList(y);
    }
    for (var key in x) {
        if (!_Utils_eqHelp(x[key], y[key], depth + 1, stack)) { return false; }
    }
    for (var key2 in y) {
        if (!(key2 in x)) { return false; }
    }
    return true;
}

// COMPARISON — only ever called on comparable values

function _Utils_cmp(x, y) {
    // A boxed char is `typeof 'object'`, so unwrap it before the primitive check.
    if (x instanceof String) {
        var a = x.valueOf(), b = y.valueOf();
        return a === b ? 0 : a < b ? -1 : 1;
    }
    // `<` first: of two strings that differ, which is what a walk down a
    // Dict meets at every node but the last, `===` says only that they do, and
    // `<` then reads them again.
    if (typeof x !== 'object') {
        return x < y ? -1 : x === y ? 0 : 1;
    }
    if (x.$ === '#2' || x.$ === '#3') {
        var n = _Utils_cmp(x.a, y.a);
        if (n !== 0) { return n; }
        n = _Utils_cmp(x.b, y.b);
        if (n !== 0) { return n; }
        return x.$ === '#3' ? _Utils_cmp(x.c, y.c) : 0;
    }
    // lists — compare by logical element sequence (chunk boundaries ignored)
    var cxi = x.$ === '::' ? x.o : 0;
    var cyi = y.$ === '::' ? y.o : 0;
    while (x.$ === '::' && y.$ === '::') {
        var m = _Utils_cmp(x.d[cxi], y.d[cyi]);
        if (m !== 0) { return m; }
        if (++cxi >= x.d.length) { x = x.b; cxi = x.$ === '::' ? x.o : 0; }
        if (++cyi >= y.d.length) { y = y.b; cyi = y.$ === '::' ? y.o : 0; }
    }
    return x.$ === '[]' ? (y.$ === '[]' ? 0 : -1) : 1;
}

// APPEND

function _Utils_ap(x, y) {
    if (typeof x === 'string') { return x + y; }
    if (x.$ === '[]') { return y; }
    // Prepend x's elements onto y as dense chunks; the copy is bounded by |x|,
    // and y's spine is shared (not copied).
    return _List_fromArrayOnto(_List_toArray(x), y);
}

// RECORD UPDATE

function _Utils_update(oldRecord, updatedFields) {
    var newRecord = {};
    for (var key in oldRecord) { newRecord[key] = oldRecord[key]; }
    for (var key2 in updatedFields) { newRecord[key2] = updatedFields[key2]; }
    return newRecord;
}

// BASICS

var $Basics$add = F2(function (a, b) { return a + b; });
var $Basics$sub = F2(function (a, b) { return a - b; });
var $Basics$mul = F2(function (a, b) { return a * b; });
var $Basics$fdiv = F2(function (a, b) { return a / b; });
var $Basics$idiv = F2(function (a, b) { return (a / b) | 0; });
var $Basics$pow = F2(function (a, b) { return Math.pow(a, b); });
var $Basics$negate = function (n) { return -n; };
var $Basics$abs = function (n) { return n < 0 ? -n : n; };
var $Basics$clamp = F3(function (lo, hi, n) { return n < lo ? lo : n > hi ? hi : n; });
var $Basics$sqrt = Math.sqrt;
var $Basics$logBase = F2(function (base, n) { return Math.log(n) / Math.log(base); });
var $Basics$e = Math.E;
var $Basics$pi = Math.PI;
var $Basics$cos = Math.cos;
var $Basics$sin = Math.sin;
var $Basics$tan = Math.tan;
var $Basics$acos = Math.acos;
var $Basics$asin = Math.asin;
var $Basics$atan = Math.atan;
var $Basics$atan2 = F2(function (y, x) { return Math.atan2(y, x); });
var $Basics$modBy = F2(function (m, n) {
    if (m === 0) { throw new Error('modBy 0 is undefined'); }
    var r = n % m;
    return (r > 0 && m < 0) || (r < 0 && m > 0) ? r + m : r;
});
var $Basics$remainderBy = F2(function (m, n) { return n % m; });
var $Basics$toFloat = function (n) { return n; };
var $Basics$round = Math.round;
var $Basics$floor = Math.floor;
var $Basics$ceiling = Math.ceil;
var $Basics$truncate = function (n) { return n | 0; };
var $Basics$eq = F2(_Utils_eq);
var $Basics$neq = F2(function (a, b) { return !_Utils_eq(a, b); });
var $Basics$lt = F2(function (a, b) { return _Utils_cmp(a, b) < 0; });
var $Basics$gt = F2(function (a, b) { return _Utils_cmp(a, b) > 0; });
var $Basics$le = F2(function (a, b) { return _Utils_cmp(a, b) < 1; });
var $Basics$ge = F2(function (a, b) { return _Utils_cmp(a, b) > -1; });
var $Basics$min = F2(function (a, b) { return _Utils_cmp(a, b) < 0 ? a : b; });
var $Basics$max = F2(function (a, b) { return _Utils_cmp(a, b) > 0 ? a : b; });
var $Basics$LT = { $: 'LT' };
var $Basics$EQ = { $: 'EQ' };
var $Basics$GT = { $: 'GT' };
var $Basics$compare = F2(function (a, b) {
    var n = _Utils_cmp(a, b);
    return n < 0 ? $Basics$LT : n ? $Basics$GT : $Basics$EQ;
});
var $Basics$not = function (b) { return !b; };
var $Basics$and = F2(function (a, b) { return a && b; });
var $Basics$or = F2(function (a, b) { return a || b; });
var $Basics$xor = F2(function (a, b) { return a !== b; });
var $Basics$append = F2(_Utils_ap);
var $Basics$identity = function (x) { return x; };
var $Basics$never = function (_n) { throw new Error('Basics.never was called (this is impossible in well-typed code)'); };
var $Basics$always = F2(function (x, _y) { return x; });
var $Basics$apL = F2(function (f, x) { return f(x); });
var $Basics$apR = F2(function (x, f) { return f(x); });
var $Basics$composeL = F3(function (g, f, x) { return g(f(x)); });
var $Basics$composeR = F3(function (f, g, x) { return g(f(x)); });

// MAYBE

var $Maybe$Nothing = { $: 'Nothing' };
var $Maybe$Just = function (a) { return { $: 'Just', a: a }; };
var $Maybe$withDefault = F2(function (fallback, maybe) {
    return maybe.$ === 'Just' ? maybe.a : fallback;
});
var $Maybe$map = F2(function (f, maybe) {
    return maybe.$ === 'Just' ? $Maybe$Just(f(maybe.a)) : maybe;
});
var $Maybe$map2 = F3(function (f, ma, mb) {
    return ma.$ === 'Just' && mb.$ === 'Just' ? $Maybe$Just(A2(f, ma.a, mb.a)) : $Maybe$Nothing;
});
var $Maybe$andThen = F2(function (f, maybe) {
    return maybe.$ === 'Just' ? f(maybe.a) : maybe;
});

// RESULT

var $Result$Ok = function (a) { return { $: 'Ok', a: a }; };
var $Result$Err = function (a) { return { $: 'Err', a: a }; };
var $Result$withDefault = F2(function (fallback, result) {
    return result.$ === 'Ok' ? result.a : fallback;
});
var $Result$map = F2(function (f, result) {
    return result.$ === 'Ok' ? $Result$Ok(f(result.a)) : result;
});
var $Result$mapError = F2(function (f, result) {
    return result.$ === 'Err' ? $Result$Err(f(result.a)) : result;
});
var $Result$andThen = F2(function (f, result) {
    return result.$ === 'Ok' ? f(result.a) : result;
});
var $Result$toMaybe = function (result) {
    return result.$ === 'Ok' ? $Maybe$Just(result.a) : $Maybe$Nothing;
};
var $Result$fromMaybe = F2(function (err, maybe) {
    return maybe.$ === 'Just' ? $Result$Ok(maybe.a) : $Result$Err(err);
});

// LIST

var $List$cons = F2(_List_Cons);
var $List$singleton = function (x) { return { $: '::', d: [x], o: 0, b: _List_Nil }; };
var $List$repeat = F2(function (n, x) {
    var out = [];
    for (; n > 0; n--) { out.push(x); }
    return _List_fromArray(out);
});
var $List$range = F2(function (lo, hi) {
    var out = [];
    for (; lo <= hi; lo++) { out.push(lo); }
    return _List_fromArray(out);
});
var $List$map = F2(function (f, xs) {
    var out = [];
    for (; xs.$ === '::'; xs = xs.b) { var d = xs.d; for (var i = xs.o, n = d.length; i < n; i++) { out.push(f(d[i])); } }
    return _List_fromArray(out);
});
var $List$indexedMap = F2(function (f, xs) {
    var out = [], k = 0;
    for (; xs.$ === '::'; xs = xs.b) { var d = xs.d; for (var i = xs.o, n = d.length; i < n; i++) { out.push(A2(f, k++, d[i])); } }
    return _List_fromArray(out);
});
var $List$foldl = F3(function (f, acc, xs) {
    for (; xs.$ === '::'; xs = xs.b) { var d = xs.d; for (var i = xs.o, n = d.length; i < n; i++) { acc = A2(f, d[i], acc); } }
    return acc;
});
var $List$foldr = F3(function (f, acc, xs) {
    if (xs.$ !== '::') { return acc; }
    // One chunk is read backwards where it is; several are gathered first.
    var arr = xs.b.$ === '[]' ? xs.d : _List_toArray(xs), lo = xs.b.$ === '[]' ? xs.o : 0;
    for (var i = arr.length; i-- > lo;) { acc = A2(f, arr[i], acc); }
    return acc;
});
var $List$filter = F2(function (isGood, xs) {
    var out = [];
    for (; xs.$ === '::'; xs = xs.b) { var d = xs.d; for (var i = xs.o, n = d.length; i < n; i++) { if (isGood(d[i])) { out.push(d[i]); } } }
    return _List_fromArray(out);
});
var $List$filterMap = F2(function (f, xs) {
    var out = [];
    for (; xs.$ === '::'; xs = xs.b) {
        var d = xs.d;
        for (var i = xs.o, n = d.length; i < n; i++) { var m = f(d[i]); if (m.$ === 'Just') { out.push(m.a); } }
    }
    return _List_fromArray(out);
});
var $List$length = function (xs) {
    var n = 0;
    for (; xs.$ === '::'; xs = xs.b) { n += xs.d.length - xs.o; }
    return n;
};
var $List$reverse = function (xs) {
    var out = _List_toArray(xs);
    out.reverse();
    return _List_fromArray(out);
};
var $List$member = F2(function (x, xs) {
    for (; xs.$ === '::'; xs = xs.b) { var d = xs.d; for (var i = xs.o, n = d.length; i < n; i++) { if (_Utils_eq(x, d[i])) { return true; } } }
    return false;
});
var $List$all = F2(function (isGood, xs) {
    for (; xs.$ === '::'; xs = xs.b) { var d = xs.d; for (var i = xs.o, n = d.length; i < n; i++) { if (!isGood(d[i])) { return false; } } }
    return true;
});
var $List$any = F2(function (isGood, xs) {
    for (; xs.$ === '::'; xs = xs.b) { var d = xs.d; for (var i = xs.o, n = d.length; i < n; i++) { if (isGood(d[i])) { return true; } } }
    return false;
});
var $List$maximum = function (xs) {
    if (xs.$ !== '::') { return $Maybe$Nothing; }
    var best = xs.d[xs.o];
    for (; xs.$ === '::'; xs = xs.b) { var d = xs.d; for (var i = xs.o, n = d.length; i < n; i++) { if (_Utils_cmp(d[i], best) > 0) { best = d[i]; } } }
    return $Maybe$Just(best);
};
var $List$minimum = function (xs) {
    if (xs.$ !== '::') { return $Maybe$Nothing; }
    var best = xs.d[xs.o];
    for (; xs.$ === '::'; xs = xs.b) { var d = xs.d; for (var i = xs.o, n = d.length; i < n; i++) { if (_Utils_cmp(d[i], best) < 0) { best = d[i]; } } }
    return $Maybe$Just(best);
};
var $List$sum = function (xs) {
    var t = 0;
    for (; xs.$ === '::'; xs = xs.b) { var d = xs.d; for (var i = xs.o, n = d.length; i < n; i++) { t += d[i]; } }
    return t;
};
var $List$product = function (xs) {
    var t = 1;
    for (; xs.$ === '::'; xs = xs.b) { var d = xs.d; for (var i = xs.o, n = d.length; i < n; i++) { t *= d[i]; } }
    return t;
};
var $List$append = F2(_Utils_ap);
var $List$concat = function (xss) {
    var out = [];
    for (; xss.$ === '::'; xss = xss.b) {
        var d = xss.d;
        for (var i = xss.o, n = d.length; i < n; i++) {
            // Element by element: `push.apply` passes a list as that many
            // arguments, and the stack holds only so many.
            for (var xs = d[i]; xs.$ === '::'; xs = xs.b) { var e = xs.d; for (var j = xs.o, m = e.length; j < m; j++) { out.push(e[j]); } }
        }
    }
    return _List_fromArray(out);
};
var $List$concatMap = F2(function (f, xs) {
    return $List$concat(A2($List$map, f, xs));
});
var $List$intersperse = F2(function (sep, xs) {
    if (xs.$ !== '::') { return xs; }
    var arr = _List_toArray(xs);
    var out = [arr[0]];
    for (var i = 1; i < arr.length; i++) { out.push(sep, arr[i]); }
    return _List_fromArray(out);
});
var $List$map2 = F3(function (f, xs, ys) {
    var ax = _List_toArray(xs), ay = _List_toArray(ys);
    var n = ax.length < ay.length ? ax.length : ay.length;
    var out = new Array(n);
    for (var i = 0; i < n; i++) { out[i] = A2(f, ax[i], ay[i]); }
    return _List_fromArray(out);
});
// What `_Utils_cmp` answers for two numbers or two strings, without the call
// or the look at what it was given.
function _List_cmpPrimitive(a, b) { return a === b ? 0 : a < b ? -1 : 1; }
// `arr` sorted as numbers by the engine's own typed-array sort, which takes no
// comparison function and is several times faster than one that does — or
// `null` if that could be told apart from sorting with `_Utils_cmp`: a NaN
// (which compares as greater than everything, from either side) or a -0
// (which compares equal to 0, so the two keep the order they came in).
// Equal numbers that are neither cannot be told apart, so where they land
// among themselves does not matter. Small integers come back as small
// integers, not as doubles.
function _List_sortNumbers(arr) {
    var n = arr.length, ints = true;
    for (var i = 0; i < n; i++) {
        var v = arr[i];
        if (v !== v || (v === 0 && 1 / v < 0)) { return null; }
        if ((v | 0) !== v) { ints = false; }
    }
    var typed = ints ? new Int32Array(arr) : new Float64Array(arr);
    typed.sort();
    var out = [];
    for (var j = 0; j < n; j++) { out.push(typed[j]); }
    return out;
}
var $List$sort = function (xs) {
    if (xs.$ !== '::') { return xs; }
    var arr = _List_toArray(xs), kind = typeof arr[0];
    if (kind === 'number') {
        var sorted = _List_sortNumbers(arr);
        return _List_fromArray(sorted === null ? arr.sort(_List_cmpPrimitive) : sorted);
    }
    // Strings: the default order is by UTF-16 code unit, which is what `<` is.
    return _List_fromArray(kind === 'string' ? arr.sort() : arr.sort(_Utils_cmp));
};
// The positions `0..n-1` in the order that sorts `keys`, which are all numbers
// (none of them NaN) or all strings: a merge sort that compares with `<` where
// it stands. `Array.prototype.sort` would call a function for every comparison,
// some seventeen hundred thousand times for a hundred thousand elements, and
// that call is most of what such a sort costs. Stable, as the built-in is.
function _List_argsort(keys, n) {
    var from = new Uint32Array(n), to = new Uint32Array(n);
    var fromKeys = keys.slice(), toKeys = keys.slice();
    for (var i = 0; i < n; i++) { from[i] = i; }
    for (var width = 1; width < n; width *= 2) {
        for (var lo = 0; lo < n; lo += 2 * width) {
            var mid = lo + width < n ? lo + width : n, hi = lo + 2 * width < n ? lo + 2 * width : n;
            var l = lo, r = mid, k = lo;
            while (l < mid && r < hi) {
                if (fromKeys[r] < fromKeys[l]) { toKeys[k] = fromKeys[r]; to[k++] = from[r++]; }
                else { toKeys[k] = fromKeys[l]; to[k++] = from[l++]; }
            }
            while (l < mid) { toKeys[k] = fromKeys[l]; to[k++] = from[l++]; }
            while (r < hi) { toKeys[k] = fromKeys[r]; to[k++] = from[r++]; }
        }
        var t = from; from = to; to = t;
        t = fromKeys; fromKeys = toKeys; toKeys = t;
    }
    return from;
}
var $List$sortBy = F2(function (toComparable, xs) {
    if (xs.$ !== '::') { return xs; }
    // Each key is worked out once, and the elements are sorted through an
    // array of their positions: asking for both keys in every comparison called
    // `toComparable` some thirty times per element of a long list.
    var arr = _List_toArray(xs), n = arr.length, keys = [], order;
    for (var i = 0; i < n; i++) { keys.push(toComparable(arr[i])); }
    var kind = typeof keys[0], small = n < 2097152, plain = true;
    if (kind === 'number') {
        for (var c = 0; c < n; c++) {
            var key = keys[c];
            // A NaN compares as greater than everything, from either side:
            // only the built-in sort with that comparison can say where it
            // ends up.
            if (key !== key) { plain = false; }
            if ((key | 0) !== key) { small = false; }
        }
    }
    if (kind === 'number' && plain && small) {
        // Keys that are 32-bit integers, and fewer than 2^21 of them: key and
        // position fit one double exactly (32 + 21 bits), and sorting those as
        // numbers sorts by key with ties in the order they came — the stable
        // sort — by the engine's typed-array sort, which calls nothing.
        var packed = new Float64Array(n);
        for (var p = 0; p < n; p++) { packed[p] = keys[p] * 2097152 + p; }
        packed.sort();
        order = new Uint32Array(n);
        for (var q = 0; q < n; q++) { var v = packed[q]; order[q] = v - Math.floor(v / 2097152) * 2097152; }
    } else if (kind === 'number' && plain) {
        order = _List_argsort(new Float64Array(keys), n);
    } else if (kind === 'string') {
        order = _List_argsort(keys, n);
    } else {
        order = [];
        for (var o = 0; o < n; o++) { order.push(o); }
        order.sort(kind !== 'object'
            ? function (i, j) { var a = keys[i], b = keys[j]; return a === b ? 0 : a < b ? -1 : 1; }
            : function (i, j) { return _Utils_cmp(keys[i], keys[j]); });
    }
    var out = [];
    for (var k = 0; k < n; k++) { out.push(arr[order[k]]); }
    return _List_fromArray(out);
});
var $List$isEmpty = function (xs) { return xs.$ === '[]'; };
var $List$head = function (xs) {
    return xs.$ === '::' ? $Maybe$Just(_List_head(xs)) : $Maybe$Nothing;
};
var $List$tail = function (xs) {
    return xs.$ === '::' ? $Maybe$Just(_List_tail(xs)) : $Maybe$Nothing;
};
var $List$take = F2(function (n, xs) {
    var out = [];
    for (; n > 0 && xs.$ === '::'; xs = xs.b) {
        var d = xs.d;
        for (var i = xs.o, m = d.length; i < m && n > 0; i++, n--) { out.push(d[i]); }
    }
    return _List_fromArray(out);
});
var $List$drop = F2(function (n, xs) {
    while (n > 0 && xs.$ === '::') {
        var avail = xs.d.length - xs.o;
        if (n < avail) { return { $: '::', d: xs.d, o: xs.o + n, b: xs.b }; }
        n -= avail;
        xs = xs.b;
    }
    return xs;
});
var $List$partition = F2(function (isGood, xs) {
    var yes = [], no = [];
    for (; xs.$ === '::'; xs = xs.b) { var d = xs.d; for (var i = xs.o, n = d.length; i < n; i++) { (isGood(d[i]) ? yes : no).push(d[i]); } }
    return { $: '#2', a: _List_fromArray(yes), b: _List_fromArray(no) };
});
var $List$unzip = function (pairs) {
    var xs = [], ys = [];
    for (; pairs.$ === '::'; pairs = pairs.b) { var d = pairs.d; for (var i = pairs.o, n = d.length; i < n; i++) { xs.push(d[i].a); ys.push(d[i].b); } }
    return { $: '#2', a: _List_fromArray(xs), b: _List_fromArray(ys) };
};

// STRING

var $String$isEmpty = function (s) { return s === ''; };
var $String$length = function (s) { return s.length; };
var $String$reverse = function (s) {
    // Only a string with a character of two units has to be taken apart by
    // character; otherwise the units are the characters.
    if (/[\uD800-\uDFFF]/.test(s)) { return Array.from(s).reverse().join(''); }
    var out = '';
    for (var i = s.length; i--;) { out += s[i]; }
    return out;
};
var $String$repeat = F2(function (n, s) { return n < 1 ? '' : s.repeat(n); });
var $String$replace = F3(function (before, after, s) { return s.split(before).join(after); });
var $String$append = F2(function (a, b) { return a + b; });
var $String$concat = function (xs) { return _List_toArray(xs).join(''); };
var $String$split = F2(function (sep, s) { return _List_fromArray(s.split(sep)); });
var $String$join = F2(function (sep, xs) { return _List_toArray(xs).join(sep); });
var $String$words = function (s) {
    return _List_fromArray(s.trim().split(/\s+/g));
};
var $String$lines = function (s) { return _List_fromArray(s.split(/\r\n|\r|\n/g)); };
var $String$slice = F3(function (a, b, s) {
    // Clamp both ends into [0, len] like elm — a negative end that underflows
    // past 0 must become 0, not leak into JS slice as an offset-from-end.
    var len = s.length;
    var start = a < 0 ? Math.max(len + a, 0) : Math.min(a, len);
    var end = b < 0 ? Math.max(len + b, 0) : Math.min(b, len);
    return s.slice(start, end);
});
var $String$left = F2(function (n, s) { return n < 1 ? '' : s.slice(0, n); });
var $String$right = F2(function (n, s) { return n < 1 ? '' : s.slice(-n); });
var $String$dropLeft = F2(function (n, s) { return n < 1 ? s : s.slice(n); });
var $String$dropRight = F2(function (n, s) { return n < 1 ? s : s.slice(0, -n); });
var $String$contains = F2(function (sub, s) { return s.indexOf(sub) > -1; });
var $String$startsWith = F2(function (sub, s) { return s.indexOf(sub) === 0; });
var $String$endsWith = F2(function (sub, s) {
    return s.length >= sub.length && s.lastIndexOf(sub) === s.length - sub.length;
});
var $String$toInt = function (s) {
    // elm accepts an optional leading +/- and any run of digits (including
    // leading zeros: "01" -> Just 1); rejects empty / non-digit / bare sign.
    var total = 0;
    var code0 = s.charCodeAt(0);
    var start = code0 === 0x2B || code0 === 0x2D ? 1 : 0;
    var i = start;
    for (; i < s.length; ++i) {
        var code = s.charCodeAt(i);
        if (code < 0x30 || 0x39 < code) { return $Maybe$Nothing; }
        total = 10 * total + code - 0x30;
    }
    return i === start ? $Maybe$Nothing : $Maybe$Just(code0 === 0x2D ? -total : total);
};
var $String$fromInt = function (n) { return String(n); };
var $String$toFloat = function (s) {
    // Match elm: reject only whitespace / hex-octal-binary markers, then coerce
    // via +s so "Infinity"/"-Infinity" parse (like JS), and NaN => Nothing.
    if (s.length === 0 || /[\sxbo]/.test(s)) { return $Maybe$Nothing; }
    var n = +s;
    return n === n ? $Maybe$Just(n) : $Maybe$Nothing;
};
var $String$fromFloat = function (n) { return String(n); };
var $String$fromChar = function (c) { return c.s; };
// The character of `s` that starts at unit `i`: two units when the first is
// a high surrogate, as elm's kernel reads it.
function _String_charAt(s, i) {
    var word = s.charCodeAt(i);
    return 0xD800 <= word && word <= 0xDBFF ? s[i] + s[i + 1] : s[i];
}
var $String$toList = function (s) {
    var out = [];
    for (var i = 0; i < s.length;) {
        var c = _String_charAt(s, i);
        i += c.length;
        out.push(_Utils_chr(c));
    }
    return _List_fromArray(out);
};
var $String$fromList = function (cs) {
    var out = '';
    for (var arr = _List_toArray(cs), i = 0; i < arr.length; i++) { out += arr[i].s; }
    return out;
};
var $String$toUpper = function (s) { return s.toUpperCase(); };
var $String$toLower = function (s) { return s.toLowerCase(); };
var $String$trim = function (s) { return s.trim(); };
var $String$trimLeft = function (s) { return s.replace(/^\s+/, ''); };
var $String$trimRight = function (s) { return s.replace(/\s+$/, ''); };
var $String$pad = F3(function (n, c, s) {
    var half = Math.max(0, n - s.length) / 2;
    return c.repeat(Math.ceil(half)) + s + c.repeat(Math.floor(half));
});
var $String$padLeft = F3(function (n, c, s) {
    return c.repeat(Math.max(0, n - s.length)) + s;
});
var $String$padRight = F3(function (n, c, s) {
    return s + c.repeat(Math.max(0, n - s.length));
});
var $String$filter = F2(function (isGood, s) {
    var out = '';
    for (var i = 0; i < s.length;) {
        var c = _String_charAt(s, i);
        i += c.length;
        if (isGood(_Utils_chr(c))) { out += c; }
    }
    return out;
});
var $String$map = F2(function (f, s) {
    var out = '';
    for (var i = 0; i < s.length;) {
        var c = _String_charAt(s, i);
        i += c.length;
        out += f(_Utils_chr(c)).s;
    }
    return out;
});

// CHAR

var $Char$toCode = function (c) { return c.c; };
var $Char$fromCode = function (n) {
    return _Utils_chr(n < 0 || 0x10FFFF < n ? '�' : String.fromCodePoint(n));
};
// The tests elm/core writes in Elm on `Char.toCode`.
var $Char$isDigit = function (c) { var code = c.c; return code <= 0x39 && 0x30 <= code; };
var $Char$isUpper = function (c) { var code = c.c; return code <= 0x5A && 0x41 <= code; };
var $Char$isLower = function (c) { var code = c.c; return 0x61 <= code && code <= 0x7A; };
var $Char$isAlpha = function (c) {
    var code = c.c;
    return (0x61 <= code && code <= 0x7A) || (code <= 0x5A && 0x41 <= code);
};
var $Char$toUpper = function (c) { return c.u || (c.u = _Utils_chr(c.s.toUpperCase())); };
var $Char$toLower = function (c) { return c.l || (c.l = _Utils_chr(c.s.toLowerCase())); };
var $Char$toLocaleUpper = function (c) { return _Utils_chr(c.s.toLocaleUpperCase()); };
var $Char$toLocaleLower = function (c) { return _Utils_chr(c.s.toLocaleLowerCase()); };

// TUPLE

var $Tuple$pair = F2(function (a, b) { return { $: '#2', a: a, b: b }; });
var $Tuple$first = function (t) { return t.a; };
var $Tuple$second = function (t) { return t.b; };
var $Tuple$mapFirst = F2(function (f, t) { return { $: '#2', a: f(t.a), b: t.b }; });
var $Tuple$mapSecond = F2(function (f, t) { return { $: '#2', a: t.a, b: f(t.b) }; });
var $Tuple$mapBoth = F3(function (f, g, t) { return { $: '#2', a: f(t.a), b: g(t.b) }; });

// DEBUG

// Escape a string the way elm's Debug.toString does: only \ \n \t \r \v \0 and
// the surrounding quote — other control chars pass through raw (JSON.stringify
// would emit \uXXXX for them, which elm does not).
function _Debug_addSlashes(str, isChar) {
    var s = String(str)
        .replace(/\\/g, '\\\\')
        .replace(/\n/g, '\\n')
        .replace(/\t/g, '\\t')
        .replace(/\r/g, '\\r')
        .replace(/\v/g, '\\v')
        .replace(/\0/g, '\\0');
    return isChar ? s.replace(/'/g, "\\'") : s.replace(/"/g, '\\"');
}
// elm's Debug value renderer. `ansi` adds the colors the REPL prints values
// in; `_Debug_toString` is the same walk with them switched off, so the two can
// never drift apart.
function _Debug_ctorColor(ansi, s) { return ansi ? '\x1b[96m' + s + '\x1b[0m' : s; }
function _Debug_numberColor(ansi, s) { return ansi ? '\x1b[95m' + s + '\x1b[0m' : s; }
function _Debug_stringColor(ansi, s) { return ansi ? '\x1b[93m' + s + '\x1b[0m' : s; }
function _Debug_charColor(ansi, s) { return ansi ? '\x1b[92m' + s + '\x1b[0m' : s; }
function _Debug_fadeColor(ansi, s) { return ansi ? '\x1b[37m' + s + '\x1b[0m' : s; }
function _Debug_internalColor(ansi, s) { return ansi ? '\x1b[36m' + s + '\x1b[0m' : s; }
function _Debug_toAnsiString(ansi, value) {
    if (value === true) { return _Debug_ctorColor(ansi, 'True'); }
    if (value === false) { return _Debug_ctorColor(ansi, 'False'); }
    if (typeof value === 'number') { return _Debug_numberColor(ansi, String(value)); }
    // A boxed String object is elm's dev-build Char representation → single quotes.
    if (value instanceof String) {
        return _Debug_charColor(ansi, "'" + _Debug_addSlashes(value.valueOf(), true) + "'");
    }
    if (typeof value === 'string') {
        return _Debug_stringColor(ansi, '"' + _Debug_addSlashes(value, false) + '"');
    }
    if (typeof value === 'function') { return _Debug_internalColor(ansi, '<function>'); }
    if (value === null || value === undefined) { return _Debug_internalColor(ansi, '<internal>'); }
    var tag = value.$;
    if (tag === '#0') { return '()'; }
    if (tag === '#2') {
        return '(' + _Debug_toAnsiString(ansi, value.a) + ',' + _Debug_toAnsiString(ansi, value.b) + ')';
    }
    if (tag === '#3') {
        return '(' + _Debug_toAnsiString(ansi, value.a) + ',' + _Debug_toAnsiString(ansi, value.b)
            + ',' + _Debug_toAnsiString(ansi, value.c) + ')';
    }
    if (tag === '[]' || tag === '::') {
        return '[' + _List_toArray(value).map(function (v) {
            return _Debug_toAnsiString(ansi, v);
        }).join(',') + ']';
    }
    // Builtin Dict/Set/Array carry collision-proof `_elm_builtin` tags (alm's
    // parser forbids that suffix in user constructor names), so a user type
    // named `Dict`/`Set`/`Array` has tag `'Dict'`/`'Set'`/`'Array'` and falls
    // through to the generic custom-type rendering below.
    if (tag === 'RBNode_elm_builtin' || tag === 'RBEmpty_elm_builtin') {
        return _Debug_ctorColor(ansi, 'Dict') + _Debug_fadeColor(ansi, '.fromList') + ' '
            + _Debug_toAnsiString(ansi, $Dict$toList(value));
    }
    if (tag === 'Set_elm_builtin') {
        return _Debug_ctorColor(ansi, 'Set') + _Debug_fadeColor(ansi, '.fromList') + ' '
            + _Debug_toAnsiString(ansi, $Dict$keys(value.d));
    }
    if (tag === 'Array_elm_builtin') {
        return _Debug_ctorColor(ansi, 'Array') + _Debug_fadeColor(ansi, '.fromList') + ' '
            + _Debug_toAnsiString(ansi, $Array$toList(value));
    }
    // Internal scheduler values (Tasks) render as `<internals>`, like elm — its
    // scheduler tags these with a number, ours with `'Task'` plus a `fork`
    // closure or numeric `tag`, which a user `Task` constructor never carries.
    if (tag === 'Task' && (typeof value.fork === 'function' || typeof value.tag === 'number')) {
        return _Debug_internalColor(ansi, '<internals>');
    }
    if (tag !== undefined) {
        var out = _Debug_ctorColor(ansi, tag);
        for (var key in value) {
            if (key === '$') { continue; }
            var s = _Debug_toAnsiString(ansi, value[key]);
            // Parenthesize by the *rendered* shape. With colors on the string
            // starts with an escape, so the leading character has to be read
            // from the uncolored rendering.
            var plain = ansi ? _Debug_toString(value[key]) : s;
            var c0 = plain[0];
            var parenless = c0 === '{' || c0 === '(' || c0 === '[' || c0 === '<'
                || c0 === '"' || c0 === "'" || plain.indexOf(' ') < 0;
            out += ' ' + (parenless ? s : '(' + s + ')');
        }
        return out;
    }
    // record — elm renders fields in alphabetical order, not definition order
    var names = [];
    for (var name in value) { names.push(name); }
    if (names.length === 0) { return '{}'; }
    names.sort();
    var fields = names.map(function (n) {
        return _Debug_fadeColor(ansi, n) + ' = ' + _Debug_toAnsiString(ansi, value[n]);
    });
    return '{ ' + fields.join(', ') + ' }';
}
function _Debug_toString(value) { return _Debug_toAnsiString(false, value); }
var $Debug$toString = _Debug_toString;
var $Debug$log = F2(function (label, value) {
    console.log(label + ': ' + _Debug_toString(value));
    return value;
});
var $Debug$todo = function (message) {
    throw new Error('TODO: ' + message);
};

// KERNEL SHIMS — compiler-internal `Elm.Kernel.*` values referenced by
// source-compiled packages (elm/core, elm-explorations/test). Mapped to alm's
// own implementations where possible; HtmlAsJson (test introspection) stubbed.
var $Elm$Kernel$Debug$toString = _Debug_toString;
var $Elm$Kernel$Debug$log = $Debug$log;
var $Elm$Kernel$Test$runThunk = function (thunk) {
    try {
        return $Result$Ok(thunk(_Utils_Tuple0));
    } catch (err) {
        return $Result$Err(err.toString());
    }
};
// elm-explorations/test's Test.Html decodes the virtual dom as elm/virtual-dom
// JSON: objects keyed by `$` (0 text, 1 node, 2 keyed, 4 tagger), with facts
// bucketed under a0 (events), a1 (styles), a3 (attributes), a4 (namespaced
// attributes) and plain DOM properties at the top level. alm's own node/attr
// representation differs, so these translate rather than acting as identity.
function _HtmlAsJson_facts(node) {
    var facts = {};
    var attrs = node.attrs;
    var classes = null; // merged like elm's className, kept under the attr bucket
    for (var i = 0; i < attrs.length; i++) {
        var a = attrs[i];
        switch (a.$) {
            case 'AStyle': {
                var styles = facts.a1 || (facts.a1 = {});
                styles[a.key] = a.val;
                break;
            }
            case 'AAttr': {
                if (a.ns) {
                    var nsAttrs = facts.a4 || (facts.a4 = {});
                    nsAttrs[a.key] = { o: a.val, f: a.ns };
                } else if (a.key === 'class') {
                    classes = classes === null ? a.val : classes + ' ' + a.val;
                } else {
                    var stringAttrs = facts.a3 || (facts.a3 = {});
                    stringAttrs[a.key] = a.val;
                }
                break;
            }
            case 'AProp': {
                // className is a property in elm; keep it merged with `class`.
                if (a.key === 'className') {
                    classes = classes === null ? a.val : classes + ' ' + a.val;
                } else {
                    facts[a.key] = a.val;
                }
                break;
            }
            case 'AEvent': {
                var events = facts.a0 || (facts.a0 = {});
                // _HtmlAsJson_eventHandler extracts `.a`, which must be a
                // VirtualDom.Handler value ({ $: ctor, a: decoder }) so
                // Test.Html.Event.simulate can pattern-match it.
                events[a.name] = { a: _HtmlAsJson_handler(a) };
                break;
            }
        }
    }
    if (classes !== null) {
        // elm/virtual-dom applies `class`/`classList` as the `className`
        // property, so classes are queried as the top-level `className`
        // property (the elm-explorations/test decoder reads them there).
        facts.className = classes;
    }
    return facts;
}

function _HtmlAsJson_handler(attr) {
    var opts = attr.opts || {};
    var ctor = opts.custom
        ? 'Custom'
        : (opts.pair && opts.stopField)
            ? 'MayStopPropagation'
            : (opts.pair && opts.preventField)
                ? 'MayPreventDefault'
                : 'Normal';
    return { $: ctor, a: attr.decoder };
}

function _HtmlAsJson_countOf(translated) {
    return typeof translated.b === 'number' ? translated.b : 0;
}

function _HtmlAsJson_translate(node) {
    while (node && node.$ === 'VLazy') { node = _VDom_forceLazy(node); }
    switch (node.$) {
        case 'VText':
            return { $: 0, a: node.text };
        case 'VMap':
            return { $: 4, j: { a: node.f }, k: _HtmlAsJson_translate(node.node) };
        case 'VKeyed': {
            var kkids = [];
            var kcount = 0;
            for (var i = 0; i < node.kids.length; i++) {
                var kt = _HtmlAsJson_translate(node.kids[i].b);
                kcount += 1 + _HtmlAsJson_countOf(kt);
                kkids.push({ a: node.kids[i].a, b: kt });
            }
            return { $: 2, c: node.tag, d: _HtmlAsJson_facts(node), e: kkids, b: kcount, f: node.ns };
        }
        default: {
            var kids = [];
            var count = 0;
            for (var j = 0; j < node.kids.length; j++) {
                var t = _HtmlAsJson_translate(node.kids[j]);
                count += 1 + _HtmlAsJson_countOf(t);
                kids.push(t);
            }
            return { $: 1, c: node.tag, d: _HtmlAsJson_facts(node), e: kids, b: count, f: node.ns };
        }
    }
}

function _HtmlAsJson_attribute(attr) {
    switch (attr.$) {
        case 'AStyle':
            return { $: 'a1', n: attr.key, o: attr.val };
        case 'AProp':
            return { $: 'a2', n: attr.key, o: { a: attr.val } };
        case 'AEvent':
            return { $: 'a0', n: attr.name, o: { a: attr.decoder, opts: attr.opts } };
        case 'AAttr':
            return attr.ns
                ? { $: 'a4', n: attr.key, o: { o: attr.val, f: attr.ns } }
                : { $: 'a3', n: attr.key, o: attr.val };
        default:
            return attr;
    }
}

var $Elm$Kernel$HtmlAsJson$toJson = function (html) { return _HtmlAsJson_translate(html); };
var $Elm$Kernel$HtmlAsJson$attributeToJson = function (attr) { return _HtmlAsJson_attribute(attr); };
var $Elm$Kernel$HtmlAsJson$eventHandler = function (h) { return h.a; };
var $Elm$Kernel$HtmlAsJson$taggerFunction = function (t) { return t.a; };

// Elm.Kernel.Markdown — elm-explorations/markdown. `toHtml` is a managed
// widget: it owns a <div> whose innerHTML the parser fills, and re-renders
// only when the source or the options change.
//
// The parser is the same `marked` build elm/markdown vendors, so the HTML
// alm renders is identical to elm's for any input.
var _Markdown_marked = function () {
    // Catch the `marked` object whatever the surrounding environment: the
    // library picks its export path by feature-detecting `module`/`exports`.
    var module = {};
    var exports = module.exports = {};

    /**
     * marked - a markdown parser
     * Copyright (c) 2011-2014, Christopher Jeffrey. (MIT Licensed)
     * https://github.com/chjj/marked
     * commit cd2f6f5b7091154c5526e79b5f3bfb4d15995a51
     */
    (function(){var block={newline:/^\n+/,code:/^( {4}[^\n]+\n*)+/,fences:noop,hr:/^( *[-*_]){3,} *(?:\n+|$)/,heading:/^ *(#{1,6}) *([^\n]+?) *#* *(?:\n+|$)/,nptable:noop,lheading:/^([^\n]+)\n *(=|-){2,} *(?:\n+|$)/,blockquote:/^( *>[^\n]+(\n(?!def)[^\n]+)*\n*)+/,list:/^( *)(bull) [\s\S]+?(?:hr|def|\n{2,}(?! )(?!\1bull )\n*|\s*$)/,html:/^ *(?:comment *(?:\n|\s*$)|closed *(?:\n{2,}|\s*$)|closing *(?:\n{2,}|\s*$))/,def:/^ *\[([^\]]+)\]: *<?([^\s>]+)>?(?: +["(]([^\n]+)[")])? *(?:\n+|$)/,table:noop,paragraph:/^((?:[^\n]+\n?(?!hr|heading|lheading|blockquote|tag|def))+)\n*/,text:/^[^\n]+/};block.bullet=/(?:[*+-]|\d+\.)/;block.item=/^( *)(bull) [^\n]*(?:\n(?!\1bull )[^\n]*)*/;block.item=replace(block.item,"gm")(/bull/g,block.bullet)();block.list=replace(block.list)(/bull/g,block.bullet)("hr","\\n+(?=\\1?(?:[-*_] *){3,}(?:\\n+|$))")("def","\\n+(?="+block.def.source+")")();block.blockquote=replace(block.blockquote)("def",block.def)();block._tag="(?!(?:"+"a|em|strong|small|s|cite|q|dfn|abbr|data|time|code"+"|var|samp|kbd|sub|sup|i|b|u|mark|ruby|rt|rp|bdi|bdo"+"|span|br|wbr|ins|del|img)\\b)\\w+(?!:/|[^\\w\\s@]*@)\\b";block.html=replace(block.html)("comment",/<!--[\s\S]*?-->/)("closed",/<(tag)[\s\S]+?<\/\1>/)("closing",/<tag(?:"[^"]*"|'[^']*'|[^'">])*?>/)(/tag/g,block._tag)();block.paragraph=replace(block.paragraph)("hr",block.hr)("heading",block.heading)("lheading",block.lheading)("blockquote",block.blockquote)("tag","<"+block._tag)("def",block.def)();block.normal=merge({},block);block.gfm=merge({},block.normal,{fences:/^ *(`{3,}|~{3,})[ \.]*(\S+)? *\n([\s\S]*?)\s*\1 *(?:\n+|$)/,paragraph:/^/,heading:/^ *(#{1,6}) +([^\n]+?) *#* *(?:\n+|$)/});block.gfm.paragraph=replace(block.paragraph)("(?!","(?!"+block.gfm.fences.source.replace("\\1","\\2")+"|"+block.list.source.replace("\\1","\\3")+"|")();block.tables=merge({},block.gfm,{nptable:/^ *(\S.*\|.*)\n *([-:]+ *\|[-| :]*)\n((?:.*\|.*(?:\n|$))*)\n*/,table:/^ *\|(.+)\n *\|( *[-:]+[-| :]*)\n((?: *\|.*(?:\n|$))*)\n*/});function Lexer(options){this.tokens=[];this.tokens.links={};this.options=options||marked.defaults;this.rules=block.normal;if(this.options.gfm){if(this.options.tables){this.rules=block.tables}else{this.rules=block.gfm}}}Lexer.rules=block;Lexer.lex=function(src,options){var lexer=new Lexer(options);return lexer.lex(src)};Lexer.prototype.lex=function(src){src=src.replace(/\r\n|\r/g,"\n").replace(/\t/g,"    ").replace(/\u00a0/g," ").replace(/\u2424/g,"\n");return this.token(src,true)};Lexer.prototype.token=function(src,top,bq){var src=src.replace(/^ +$/gm,""),next,loose,cap,bull,b,item,space,i,l;while(src){if(cap=this.rules.newline.exec(src)){src=src.substring(cap[0].length);if(cap[0].length>1){this.tokens.push({type:"space"})}}if(cap=this.rules.code.exec(src)){src=src.substring(cap[0].length);cap=cap[0].replace(/^ {4}/gm,"");this.tokens.push({type:"code",text:!this.options.pedantic?cap.replace(/\n+$/,""):cap});continue}if(cap=this.rules.fences.exec(src)){src=src.substring(cap[0].length);this.tokens.push({type:"code",lang:cap[2],text:cap[3]||""});continue}if(cap=this.rules.heading.exec(src)){src=src.substring(cap[0].length);this.tokens.push({type:"heading",depth:cap[1].length,text:cap[2]});continue}if(top&&(cap=this.rules.nptable.exec(src))){src=src.substring(cap[0].length);item={type:"table",header:cap[1].replace(/^ *| *\| *$/g,"").split(/ *\| */),align:cap[2].replace(/^ *|\| *$/g,"").split(/ *\| */),cells:cap[3].replace(/\n$/,"").split("\n")};for(i=0;i<item.align.length;i++){if(/^ *-+: *$/.test(item.align[i])){item.align[i]="right"}else if(/^ *:-+: *$/.test(item.align[i])){item.align[i]="center"}else if(/^ *:-+ *$/.test(item.align[i])){item.align[i]="left"}else{item.align[i]=null}}for(i=0;i<item.cells.length;i++){item.cells[i]=item.cells[i].split(/ *\| */)}this.tokens.push(item);continue}if(cap=this.rules.lheading.exec(src)){src=src.substring(cap[0].length);this.tokens.push({type:"heading",depth:cap[2]==="="?1:2,text:cap[1]});continue}if(cap=this.rules.hr.exec(src)){src=src.substring(cap[0].length);this.tokens.push({type:"hr"});continue}if(cap=this.rules.blockquote.exec(src)){src=src.substring(cap[0].length);this.tokens.push({type:"blockquote_start"});cap=cap[0].replace(/^ *> ?/gm,"");this.token(cap,top,true);this.tokens.push({type:"blockquote_end"});continue}if(cap=this.rules.list.exec(src)){src=src.substring(cap[0].length);bull=cap[2];this.tokens.push({type:"list_start",ordered:bull.length>1});cap=cap[0].match(this.rules.item);next=false;l=cap.length;i=0;for(;i<l;i++){item=cap[i];space=item.length;item=item.replace(/^ *([*+-]|\d+\.) +/,"");if(~item.indexOf("\n ")){space-=item.length;item=!this.options.pedantic?item.replace(new RegExp("^ {1,"+space+"}","gm"),""):item.replace(/^ {1,4}/gm,"")}if(this.options.smartLists&&i!==l-1){b=block.bullet.exec(cap[i+1])[0];if(bull!==b&&!(bull.length>1&&b.length>1)){src=cap.slice(i+1).join("\n")+src;i=l-1}}loose=next||/\n\n(?!\s*$)/.test(item);if(i!==l-1){next=item.charAt(item.length-1)==="\n";if(!loose)loose=next}this.tokens.push({type:loose?"loose_item_start":"list_item_start"});this.token(item,false,bq);this.tokens.push({type:"list_item_end"})}this.tokens.push({type:"list_end"});continue}if(cap=this.rules.html.exec(src)){src=src.substring(cap[0].length);this.tokens.push({type:this.options.sanitize?"paragraph":"html",pre:!this.options.sanitizer&&(cap[1]==="pre"||cap[1]==="script"||cap[1]==="style"),text:cap[0]});continue}if(!bq&&top&&(cap=this.rules.def.exec(src))){src=src.substring(cap[0].length);this.tokens.links[cap[1].toLowerCase()]={href:cap[2],title:cap[3]};continue}if(top&&(cap=this.rules.table.exec(src))){src=src.substring(cap[0].length);item={type:"table",header:cap[1].replace(/^ *| *\| *$/g,"").split(/ *\| */),align:cap[2].replace(/^ *|\| *$/g,"").split(/ *\| */),cells:cap[3].replace(/(?: *\| *)?\n$/,"").split("\n")};for(i=0;i<item.align.length;i++){if(/^ *-+: *$/.test(item.align[i])){item.align[i]="right"}else if(/^ *:-+: *$/.test(item.align[i])){item.align[i]="center"}else if(/^ *:-+ *$/.test(item.align[i])){item.align[i]="left"}else{item.align[i]=null}}for(i=0;i<item.cells.length;i++){item.cells[i]=item.cells[i].replace(/^ *\| *| *\| *$/g,"").split(/ *\| */)}this.tokens.push(item);continue}if(top&&(cap=this.rules.paragraph.exec(src))){src=src.substring(cap[0].length);this.tokens.push({type:"paragraph",text:cap[1].charAt(cap[1].length-1)==="\n"?cap[1].slice(0,-1):cap[1]});continue}if(cap=this.rules.text.exec(src)){src=src.substring(cap[0].length);this.tokens.push({type:"text",text:cap[0]});continue}if(src){throw new Error("Infinite loop on byte: "+src.charCodeAt(0))}}return this.tokens};var inline={escape:/^\\([\\`*{}\[\]()#+\-.!_>])/,autolink:/^<([^ >]+(@|:\/)[^ >]+)>/,url:noop,tag:/^<!--[\s\S]*?-->|^<\/?\w+(?:"[^"]*"|'[^']*'|[^'">])*?>/,link:/^!?\[(inside)\]\(href\)/,reflink:/^!?\[(inside)\]\s*\[([^\]]*)\]/,nolink:/^!?\[((?:\[[^\]]*\]|[^\[\]])*)\]/,strong:/^_\_([\s\S]+?)_\_(?!_)|^\*\*([\s\S]+?)\*\*(?!\*)/,em:/^\b_((?:[^_]|_\_)+?)_\b|^\*((?:\*\*|[\s\S])+?)\*(?!\*)/,code:/^(`+)\s*([\s\S]*?[^`])\s*\1(?!`)/,br:/^ {2,}\n(?!\s*$)/,del:noop,text:/^[\s\S]+?(?=[\\<!\[_*`]| {2,}\n|$)/};inline._inside=/(?:\[[^\]]*\]|[^\[\]]|\](?=[^\[]*\]))*/;inline._href=/\s*<?([\s\S]*?)>?(?:\s+['"]([\s\S]*?)['"])?\s*/;inline.link=replace(inline.link)("inside",inline._inside)("href",inline._href)();inline.reflink=replace(inline.reflink)("inside",inline._inside)();inline.normal=merge({},inline);inline.pedantic=merge({},inline.normal,{strong:/^_\_(?=\S)([\s\S]*?\S)_\_(?!_)|^\*\*(?=\S)([\s\S]*?\S)\*\*(?!\*)/,em:/^_(?=\S)([\s\S]*?\S)_(?!_)|^\*(?=\S)([\s\S]*?\S)\*(?!\*)/});inline.gfm=merge({},inline.normal,{escape:replace(inline.escape)("])","~|])")(),url:/^(https?:\/\/[^\s<]+[^<.,:;"')\]\s])/,del:/^~~(?=\S)([\s\S]*?\S)~~/,text:replace(inline.text)("]|","~]|")("|","|https?://|")()});inline.breaks=merge({},inline.gfm,{br:replace(inline.br)("{2,}","*")(),text:replace(inline.gfm.text)("{2,}","*")()});function InlineLexer(links,options){this.options=options||marked.defaults;this.links=links;this.rules=inline.normal;this.renderer=this.options.renderer||new Renderer;this.renderer.options=this.options;if(!this.links){throw new Error("Tokens array requires a `links` property.")}if(this.options.gfm){if(this.options.breaks){this.rules=inline.breaks}else{this.rules=inline.gfm}}else if(this.options.pedantic){this.rules=inline.pedantic}}InlineLexer.rules=inline;InlineLexer.output=function(src,links,options){var inline=new InlineLexer(links,options);return inline.output(src)};InlineLexer.prototype.output=function(src){var out="",link,text,href,cap;while(src){if(cap=this.rules.escape.exec(src)){src=src.substring(cap[0].length);out+=cap[1];continue}if(cap=this.rules.autolink.exec(src)){src=src.substring(cap[0].length);if(cap[2]==="@"){text=cap[1].charAt(6)===":"?this.mangle(cap[1].substring(7)):this.mangle(cap[1]);href=this.mangle("mailto:")+text}else{text=escape(cap[1]);href=text}out+=this.renderer.link(href,null,text);continue}if(!this.inLink&&(cap=this.rules.url.exec(src))){src=src.substring(cap[0].length);text=escape(cap[1]);href=text;out+=this.renderer.link(href,null,text);continue}if(cap=this.rules.tag.exec(src)){if(!this.inLink&&/^<a /i.test(cap[0])){this.inLink=true}else if(this.inLink&&/^<\/a>/i.test(cap[0])){this.inLink=false}src=src.substring(cap[0].length);out+=this.options.sanitize?this.options.sanitizer?this.options.sanitizer(cap[0]):escape(cap[0]):cap[0];continue}if(cap=this.rules.link.exec(src)){src=src.substring(cap[0].length);this.inLink=true;out+=this.outputLink(cap,{href:cap[2],title:cap[3]});this.inLink=false;continue}if((cap=this.rules.reflink.exec(src))||(cap=this.rules.nolink.exec(src))){src=src.substring(cap[0].length);link=(cap[2]||cap[1]).replace(/\s+/g," ");link=this.links[link.toLowerCase()];if(!link||!link.href){out+=cap[0].charAt(0);src=cap[0].substring(1)+src;continue}this.inLink=true;out+=this.outputLink(cap,link);this.inLink=false;continue}if(cap=this.rules.strong.exec(src)){src=src.substring(cap[0].length);out+=this.renderer.strong(this.output(cap[2]||cap[1]));continue}if(cap=this.rules.em.exec(src)){src=src.substring(cap[0].length);out+=this.renderer.em(this.output(cap[2]||cap[1]));continue}if(cap=this.rules.code.exec(src)){src=src.substring(cap[0].length);out+=this.renderer.codespan(escape(cap[2],true));continue}if(cap=this.rules.br.exec(src)){src=src.substring(cap[0].length);out+=this.renderer.br();continue}if(cap=this.rules.del.exec(src)){src=src.substring(cap[0].length);out+=this.renderer.del(this.output(cap[1]));continue}if(cap=this.rules.text.exec(src)){src=src.substring(cap[0].length);out+=this.renderer.text(escape(this.smartypants(cap[0])));continue}if(src){throw new Error("Infinite loop on byte: "+src.charCodeAt(0))}}return out};InlineLexer.prototype.outputLink=function(cap,link){var href=escape(link.href),title=link.title?escape(link.title):null;return cap[0].charAt(0)!=="!"?this.renderer.link(href,title,this.output(cap[1])):this.renderer.image(href,title,escape(cap[1]))};InlineLexer.prototype.smartypants=function(text){if(!this.options.smartypants)return text;return text.replace(/---/g,"—").replace(/--/g,"–").replace(/(^|[-\u2014\/(\[{"\s])'/g,"$1‘").replace(/'/g,"’").replace(/(^|[-\u2014\/(\[{\u2018\s])"/g,"$1“").replace(/"/g,"”").replace(/\.{3}/g,"…")};InlineLexer.prototype.mangle=function(text){if(!this.options.mangle)return text;var out="",l=text.length,i=0,ch;for(;i<l;i++){ch=text.charCodeAt(i);if(Math.random()>.5){ch="x"+ch.toString(16)}out+="&#"+ch+";"}return out};function Renderer(options){this.options=options||{}}Renderer.prototype.code=function(code,lang,escaped){if(this.options.highlight){var out=this.options.highlight(code,lang);if(out!=null&&out!==code){escaped=true;code=out}}if(!lang){return"<pre><code>"+(escaped?code:escape(code,true))+"\n</code></pre>"}return'<pre><code class="'+this.options.langPrefix+escape(lang,true)+'">'+(escaped?code:escape(code,true))+"\n</code></pre>\n"};Renderer.prototype.blockquote=function(quote){return"<blockquote>\n"+quote+"</blockquote>\n"};Renderer.prototype.html=function(html){return html};Renderer.prototype.heading=function(text,level,raw){return"<h"+level+' id="'+this.options.headerPrefix+raw.toLowerCase().replace(/[^\w]+/g,"-")+'">'+text+"</h"+level+">\n"};Renderer.prototype.hr=function(){return this.options.xhtml?"<hr/>\n":"<hr>\n"};Renderer.prototype.list=function(body,ordered){var type=ordered?"ol":"ul";return"<"+type+">\n"+body+"</"+type+">\n"};Renderer.prototype.listitem=function(text){return"<li>"+text+"</li>\n"};Renderer.prototype.paragraph=function(text){return"<p>"+text+"</p>\n"};Renderer.prototype.table=function(header,body){return"<table>\n"+"<thead>\n"+header+"</thead>\n"+"<tbody>\n"+body+"</tbody>\n"+"</table>\n"};Renderer.prototype.tablerow=function(content){return"<tr>\n"+content+"</tr>\n"};Renderer.prototype.tablecell=function(content,flags){var type=flags.header?"th":"td";var tag=flags.align?"<"+type+' style="text-align:'+flags.align+'">':"<"+type+">";return tag+content+"</"+type+">\n"};Renderer.prototype.strong=function(text){return"<strong>"+text+"</strong>"};Renderer.prototype.em=function(text){return"<em>"+text+"</em>"};Renderer.prototype.codespan=function(text){return"<code>"+text+"</code>"};Renderer.prototype.br=function(){return this.options.xhtml?"<br/>":"<br>"};Renderer.prototype.del=function(text){return"<del>"+text+"</del>"};Renderer.prototype.link=function(href,title,text){if(this.options.sanitize){try{var prot=decodeURIComponent(unescape(href)).replace(/[^\w:]/g,"").toLowerCase()}catch(e){return""}if(prot.indexOf("javascript:")===0||prot.indexOf("vbscript:")===0||prot.indexOf("data:")===0){return""}}var out='<a href="'+href+'"';if(title){out+=' title="'+title+'"'}out+=">"+text+"</a>";return out};Renderer.prototype.image=function(href,title,text){var out='<img src="'+href+'" alt="'+text+'"';if(title){out+=' title="'+title+'"'}out+=this.options.xhtml?"/>":">";return out};Renderer.prototype.text=function(text){return text};function Parser(options){this.tokens=[];this.token=null;this.options=options||marked.defaults;this.options.renderer=this.options.renderer||new Renderer;this.renderer=this.options.renderer;this.renderer.options=this.options}Parser.parse=function(src,options,renderer){var parser=new Parser(options,renderer);return parser.parse(src)};Parser.prototype.parse=function(src){this.inline=new InlineLexer(src.links,this.options,this.renderer);this.tokens=src.reverse();var out="";while(this.next()){out+=this.tok()}return out};Parser.prototype.next=function(){return this.token=this.tokens.pop()};Parser.prototype.peek=function(){return this.tokens[this.tokens.length-1]||0};Parser.prototype.parseText=function(){var body=this.token.text;while(this.peek().type==="text"){body+="\n"+this.next().text}return this.inline.output(body)};Parser.prototype.tok=function(){switch(this.token.type){case"space":{return""}case"hr":{return this.renderer.hr()}case"heading":{return this.renderer.heading(this.inline.output(this.token.text),this.token.depth,this.token.text)}case"code":{return this.renderer.code(this.token.text,this.token.lang,this.token.escaped)}case"table":{var header="",body="",i,row,cell,flags,j;cell="";for(i=0;i<this.token.header.length;i++){flags={header:true,align:this.token.align[i]};cell+=this.renderer.tablecell(this.inline.output(this.token.header[i]),{header:true,align:this.token.align[i]})}header+=this.renderer.tablerow(cell);for(i=0;i<this.token.cells.length;i++){row=this.token.cells[i];cell="";for(j=0;j<row.length;j++){cell+=this.renderer.tablecell(this.inline.output(row[j]),{header:false,align:this.token.align[j]})}body+=this.renderer.tablerow(cell)}return this.renderer.table(header,body)}case"blockquote_start":{var body="";while(this.next().type!=="blockquote_end"){body+=this.tok()}return this.renderer.blockquote(body)}case"list_start":{var body="",ordered=this.token.ordered;while(this.next().type!=="list_end"){body+=this.tok()}return this.renderer.list(body,ordered)}case"list_item_start":{var body="";while(this.next().type!=="list_item_end"){body+=this.token.type==="text"?this.parseText():this.tok()}return this.renderer.listitem(body)}case"loose_item_start":{var body="";while(this.next().type!=="list_item_end"){body+=this.tok()}return this.renderer.listitem(body)}case"html":{var html=!this.token.pre&&!this.options.pedantic?this.inline.output(this.token.text):this.token.text;return this.renderer.html(html)}case"paragraph":{return this.renderer.paragraph(this.inline.output(this.token.text))}case"text":{return this.renderer.paragraph(this.parseText())}}};function escape(html,encode){return html.replace(!encode?/&(?!#?\w+;)/g:/&/g,"&amp;").replace(/</g,"&lt;").replace(/>/g,"&gt;").replace(/"/g,"&quot;").replace(/'/g,"&#39;")}function unescape(html){return html.replace(/&(#(?:\d+)|(?:#x[0-9A-Fa-f]+)|(?:\w+));?/g,function(_,n){n=n.toLowerCase();if(n==="colon")return":";if(n.charAt(0)==="#"){return n.charAt(1)==="x"?String.fromCharCode(parseInt(n.substring(2),16)):String.fromCharCode(+n.substring(1))}return""})}function replace(regex,opt){regex=regex.source;opt=opt||"";return function self(name,val){if(!name)return new RegExp(regex,opt);val=val.source||val;val=val.replace(/(^|[^\[])\^/g,"$1");regex=regex.replace(name,val);return self}}function noop(){}noop.exec=noop;function merge(obj){var i=1,target,key;for(;i<arguments.length;i++){target=arguments[i];for(key in target){if(Object.prototype.hasOwnProperty.call(target,key)){obj[key]=target[key]}}}return obj}function marked(src,opt,callback){if(callback||typeof opt==="function"){if(!callback){callback=opt;opt=null}opt=merge({},marked.defaults,opt||{});var highlight=opt.highlight,tokens,pending,i=0;try{tokens=Lexer.lex(src,opt)}catch(e){return callback(e)}pending=tokens.length;var done=function(err){if(err){opt.highlight=highlight;return callback(err)}var out;try{out=Parser.parse(tokens,opt)}catch(e){err=e}opt.highlight=highlight;return err?callback(err):callback(null,out)};if(!highlight||highlight.length<3){return done()}delete opt.highlight;if(!pending)return done();for(;i<tokens.length;i++){(function(token){if(token.type!=="code"){return--pending||done()}return highlight(token.text,token.lang,function(err,code){if(err)return done(err);if(code==null||code===token.text){return--pending||done()}token.text=code;token.escaped=true;--pending||done()})})(tokens[i])}return}try{if(opt)opt=merge({},marked.defaults,opt);return Parser.parse(Lexer.lex(src,opt),opt)}catch(e){e.message+="\nPlease report this to https://github.com/chjj/marked.";if((opt||marked.defaults).silent){return"<p>An error occured:</p><pre>"+escape(e.message+"",true)+"</pre>"}throw e}}marked.options=marked.setOptions=function(opt){merge(marked.defaults,opt);return marked};marked.defaults={gfm:true,tables:true,breaks:false,pedantic:false,sanitize:false,sanitizer:null,mangle:true,smartLists:false,silent:false,highlight:null,langPrefix:"lang-",smartypants:false,headerPrefix:"",renderer:new Renderer,xhtml:false};marked.Parser=Parser;marked.parser=Parser.parse;marked.Renderer=Renderer;marked.Lexer=Lexer;marked.lexer=Lexer.lex;marked.InlineLexer=InlineLexer;marked.inlineLexer=InlineLexer.output;marked.parse=marked;if(typeof module!=="undefined"&&typeof exports==="object"){module.exports=marked}else if(typeof define==="function"&&define.amd){define(function(){return marked})}else{this.marked=marked}}).call(function(){return this||(typeof window!=="undefined"?window:global)}());

    return module.exports;
}();

function _Markdown_formatOptions(options) {
    function toHighlight(code, lang) {
        if (!lang && options.defaultHighlighting.$ === 'Just') {
            lang = options.defaultHighlighting.a;
        }
        if (typeof hljs !== 'undefined' && lang && hljs.listLanguages().indexOf(lang) >= 0) {
            return hljs.highlight(lang, code, true).value;
        }
        return code;
    }
    // `githubFlavored` is a `Maybe { tables, breaks }`: Nothing leaves `.a`
    // undefined, which is the falsy `gfm` marked wants.
    var gfm = options.githubFlavored.a;
    return {
        highlight: toHighlight,
        gfm: gfm,
        tables: gfm && gfm.tables,
        breaks: gfm && gfm.breaks,
        sanitize: options.sanitize,
        smartypants: options.smartypants
    };
}

function _Markdown_replace(model, div) {
    div.innerHTML = _Markdown_marked(model.markdown, _Markdown_formatOptions(model.options));
    return div;
}

function _Markdown_render(model) {
    return _Markdown_replace(model, _VirtualDom_doc.createElement('div'));
}

function _Markdown_diff(x, y) {
    // alm's widget protocol always applies the returned patcher, so an
    // unchanged widget returns the identity rather than elm's `false`.
    return x.markdown === y.markdown && x.options === y.options
        ? function (div) { return div; }
        : function (div) { return _Markdown_replace(y, div); };
}

var $Elm$Kernel$Markdown$toHtml = F3(function (options, factList, rawMarkdown) {
    return _VirtualDom_custom(
        factList,
        { options: options, markdown: rawMarkdown },
        _Markdown_render,
        _Markdown_diff
    );
});

// Elm.Kernel.Benchmark — elm-explorations/benchmark. An Operation is the
// thunk itself; sampling runs it n times and reports the elapsed
// milliseconds, reporting a blown stack as the package's own error value.
var _Benchmark_getTimestamp = typeof performance !== 'undefined'
    ? performance.now.bind(performance)
    : Date.now;

var $Elm$Kernel$Benchmark$operation = function (thunk) { return thunk; };

var $Elm$Kernel$Benchmark$sample = F2(function (n, operation) {
    return _Task(function (ok, err) {
        var start = _Benchmark_getTimestamp();
        try {
            for (var i = 0; i < n; i++) { operation(_Utils_Tuple0); }
        } catch (error) {
            err(error instanceof RangeError
                ? $Benchmark$LowLevel$StackOverflow
                : $Benchmark$LowLevel$UnknownError(error.message));
            return;
        }
        ok(_Benchmark_getTimestamp() - start);
    });
});

// Elm.Kernel.Parser — string-scanning primitives for elm/parser (ported from
// its reference kernel; Char is a plain JS string here, tuples are #2/#3).
var $Elm$Kernel$Parser$isSubString = F5(function (small, offset, row, col, big) {
    var smallLength = small.length;
    var isGood = offset + smallLength <= big.length;
    for (var i = 0; isGood && i < smallLength;) {
        var code = big.charCodeAt(offset);
        isGood = small[i++] === big[offset++]
            && (code === 0x0A ? (row++, col = 1)
                : (col++, (code & 0xF800) === 0xD800 ? small[i++] === big[offset++] : 1));
    }
    return { $: '#3', a: isGood ? offset : -1, b: row, c: col };
});
var $Elm$Kernel$Parser$isSubChar = F3(function (predicate, offset, string) {
    // The predicate is `Char -> Bool`, so hand it a boxed char (dev-build Char rep).
    return string.length <= offset ? -1
        : (string.charCodeAt(offset) & 0xF800) === 0xD800
            ? (predicate(_Utils_chr(string.substr(offset, 2))) ? offset + 2 : -1)
        : predicate(_Utils_chr(string[offset])) ? (string[offset] === '\n' ? -2 : offset + 1) : -1;
});
var $Elm$Kernel$Parser$isAsciiCode = F3(function (code, offset, string) {
    return string.charCodeAt(offset) === code;
});
var $Elm$Kernel$Parser$chompBase10 = F2(function (offset, string) {
    for (; offset < string.length; offset++) {
        var code = string.charCodeAt(offset);
        if (code < 0x30 || 0x39 < code) { return offset; }
    }
    return offset;
});
var $Elm$Kernel$Parser$consumeBase = F3(function (base, offset, string) {
    for (var total = 0; offset < string.length; offset++) {
        var digit = string.charCodeAt(offset) - 0x30;
        if (digit < 0 || base <= digit) { break; }
        total = base * total + digit;
    }
    return { $: '#2', a: offset, b: total };
});
var $Elm$Kernel$Parser$consumeBase16 = F2(function (offset, string) {
    for (var total = 0; offset < string.length; offset++) {
        var code = string.charCodeAt(offset);
        if (0x30 <= code && code <= 0x39) { total = 16 * total + code - 0x30; }
        else if (0x41 <= code && code <= 0x46) { total = 16 * total + code - 55; }
        else if (0x61 <= code && code <= 0x66) { total = 16 * total + code - 87; }
        else { break; }
    }
    return { $: '#2', a: offset, b: total };
});
var $Elm$Kernel$Parser$findSubString = F5(function (small, offset, row, col, big) {
    var newOffset = big.indexOf(small, offset);
    var target = newOffset < 0 ? big.length : newOffset + small.length;
    while (offset < target) {
        var code = big.charCodeAt(offset++);
        code === 0x0A ? (col = 1, row++) : (col++, (code & 0xF800) === 0xD800 && offset++);
    }
    return { $: '#3', a: newOffset, b: row, c: col };
});

// Elm.Kernel.Regex — elm/regex 1.0 runtime, ported from the reference kernel.
// A `Regex` is a JS `RegExp` (always global-flagged). `Regex.Match` is a record
// alias { match, index, number, submatches }, built here as a plain object.

var $Elm$Kernel$Regex$never = /.^/;
var $Elm$Kernel$Regex$infinity = Infinity;
var $Elm$Kernel$Regex$fromStringWith = F2(function (options, string) {
    var flags = 'g';
    if (options.multiline) { flags += 'm'; }
    if (options.caseInsensitive) { flags += 'i'; }
    try {
        return $Maybe$Just(new RegExp(string, flags));
    } catch (error) {
        return $Maybe$Nothing;
    }
});
var $Elm$Kernel$Regex$contains = F2(function (re, string) {
    var out = string.match(re) !== null;
    re.lastIndex = 0;
    return out;
});
function _Regex_submatches(result) {
    var i = result.length - 1;
    var subs = new Array(i);
    while (i-- > 0) {
        var sm = result[i + 1];
        subs[i] = sm ? $Maybe$Just(sm) : $Maybe$Nothing;
    }
    return _List_fromArray(subs);
}
var $Elm$Kernel$Regex$findAtMost = F3(function (n, re, str) {
    var out = [];
    var number = 0;
    var lastIndex = re.lastIndex;
    var prevLastIndex = -1;
    var result;
    while (number++ < n && (result = re.exec(str))) {
        if (prevLastIndex === re.lastIndex) { break; }
        out.push({ $: 'Match', match: result[0], index: result.index,
                   number: number, submatches: _Regex_submatches(result) });
        prevLastIndex = re.lastIndex;
    }
    re.lastIndex = lastIndex;
    return _List_fromArray(out);
});
var $Elm$Kernel$Regex$replaceAtMost = F4(function (n, re, replacer, string) {
    var count = 0;
    function jsReplacer() {
        if (count++ >= n) { return arguments[0]; }
        var args = arguments;
        var i = args.length - 3;
        var subs = new Array(i);
        while (i-- > 0) {
            var sm = args[i + 1];
            subs[i] = sm ? $Maybe$Just(sm) : $Maybe$Nothing;
        }
        var m = { $: 'Match', match: args[0], index: args[args.length - 2],
                  number: count, submatches: _List_fromArray(subs) };
        return replacer(m);
    }
    return string.replace(re, jsReplacer);
});
var $Elm$Kernel$Regex$splitAtMost = F3(function (n, re, str) {
    var out = [];
    var start = re.lastIndex;
    var restIndex = 0;
    var result;
    while (n-- && (result = re.exec(str))) {
        out.push(str.slice(restIndex, result.index));
        restIndex = result.index + result[0].length;
    }
    out.push(str.slice(restIndex));
    re.lastIndex = start;
    return _List_fromArray(out);
});

// Elm.Kernel.Bytes — a real elm/bytes 1.0.8 runtime ported from the reference
// kernel (Elm/Kernel/Bytes.js), adapted to alm's value representations.
//
// A `Bytes` value is represented as a JS `DataView` (matching the reference).
// `width` reads `.byteLength`; `encode` allocates an `ArrayBuffer`, writes into
// it via a `DataView`, and returns that view; `read_bytes` returns a sub-`DataView`.
//
// The generated Elm `Bytes.Encode.write`/`getWidth` are subject to dead-code
// elimination (they are only reachable from this kernel, which alm does not scan
// for dependencies), so `encode` cannot rely on them. Instead it walks the
// `Encoder` tree here, pattern-matching on the constructor tags alm emits for
// `Bytes.Encode.Encoder` (`I8`/`I16`/`I32`/`U8`/`U16`/`U32`/`F32`/`F64`/`Seq`/
// `Utf8`/`Bytes`). Endianness values are `{ $: 'LE' }` / `{ $: 'BE' }`.

function _Bytes_isLE(endianness) { return endianness.$ === 'LE'; }

// The UTF-8 byte length of a string (not `.length`, which counts UTF-16 units).
function _Bytes_getStringWidth(string) {
	for (var width = 0, i = 0; i < string.length; i++) {
		var code = string.charCodeAt(i);
		width +=
			(code < 0x80) ? 1 :
			(code < 0x800) ? 2 :
			(code < 0xD800 || 0xDBFF < code) ? 3 : (i++, 4);
	}
	return width;
}

// Write `string` as UTF-8 into `mb` at `offset`; return the new offset.
function _Bytes_writeString(mb, offset, string) {
	for (var i = 0; i < string.length; i++) {
		var code = string.charCodeAt(i);
		offset +=
			(code < 0x80)
				? (mb.setUint8(offset, code), 1)
				:
			(code < 0x800)
				? (mb.setUint16(offset,
					0xC080 | (code >>> 6 & 0x1F) << 8 | code & 0x3F), 2)
				:
			(code < 0xD800 || 0xDBFF < code)
				? (mb.setUint16(offset,
					0xE080 | (code >>> 12 & 0xF) << 8 | code >>> 6 & 0x3F)
				, mb.setUint8(offset + 2, 0x80 | code & 0x3F), 3)
				:
				(code = (code - 0xD800) * 0x400 + string.charCodeAt(++i) - 0xDC00 + 0x10000
				, mb.setUint32(offset,
					0xF0808080
					| (code >>> 18 & 0x7) << 24
					| (code >>> 12 & 0x3F) << 16
					| (code >>> 6 & 0x3F) << 8
					| code & 0x3F), 4);
	}
	return offset;
}

// Copy the bytes of DataView `bytes` into `mb` at `offset`; return new offset.
function _Bytes_writeBytes(mb, offset, bytes) {
	for (var i = 0, len = bytes.byteLength, limit = len - 4; i <= limit; i += 4) {
		mb.setUint32(offset + i, bytes.getUint32(i));
	}
	for (; i < len; i++) {
		mb.setUint8(offset + i, bytes.getUint8(i));
	}
	return offset + len;
}

// Total width, in bytes, of an `Encoder` tree. `Seq`/`Utf8` carry a precomputed
// width in `.a` (via `Bytes.Encode.sequence`/`string`), mirroring the reference.
function _Bytes_encoderWidth(encoder) {
	switch (encoder.$) {
		case 'I8': case 'U8': return 1;
		case 'I16': case 'U16': return 2;
		case 'I32': case 'U32': case 'F32': return 4;
		case 'F64': return 8;
		case 'Seq': return encoder.a;
		case 'Utf8': return encoder.a;
		case 'Bytes': return encoder.a.byteLength;
	}
	return 0;
}

// Write an `Encoder` tree into `mb` at `offset`; return the new offset.
function _Bytes_writeEncoder(mb, offset, encoder) {
	switch (encoder.$) {
		case 'I8': mb.setInt8(offset, encoder.a); return offset + 1;
		case 'U8': mb.setUint8(offset, encoder.a); return offset + 1;
		case 'I16': mb.setInt16(offset, encoder.b, _Bytes_isLE(encoder.a)); return offset + 2;
		case 'U16': mb.setUint16(offset, encoder.b, _Bytes_isLE(encoder.a)); return offset + 2;
		case 'I32': mb.setInt32(offset, encoder.b, _Bytes_isLE(encoder.a)); return offset + 4;
		case 'U32': mb.setUint32(offset, encoder.b, _Bytes_isLE(encoder.a)); return offset + 4;
		case 'F32': mb.setFloat32(offset, encoder.b, _Bytes_isLE(encoder.a)); return offset + 4;
		case 'F64': mb.setFloat64(offset, encoder.b, _Bytes_isLE(encoder.a)); return offset + 8;
		case 'Seq': {
			var arr = _List_toArray(encoder.b);
			for (var i = 0; i < arr.length; i++) {
				offset = _Bytes_writeEncoder(mb, offset, arr[i]);
			}
			return offset;
		}
		case 'Utf8': return _Bytes_writeString(mb, offset, encoder.b);
		case 'Bytes': return _Bytes_writeBytes(mb, offset, encoder.a);
	}
	return offset;
}

// `getHostEndianness : Task x Endianness` — resolves to LE on little-endian
// machines (virtually all of them), otherwise BE.
var $Elm$Kernel$Bytes$getHostEndianness = F2(function (le, be) {
	return $Task$succeed(new Uint8Array(new Uint32Array([1]).buffer)[0] === 1 ? le : be);
});
var $Elm$Kernel$Bytes$width = function (bytes) { return bytes.byteLength; };
var $Elm$Kernel$Bytes$getStringWidth = function (s) { return _Bytes_getStringWidth(s); };
var $Elm$Kernel$Bytes$encode = function (encoder) {
	var mb = new DataView(new ArrayBuffer(_Bytes_encoderWidth(encoder)));
	_Bytes_writeEncoder(mb, 0, encoder);
	return mb;
};

// A decoder is `Bytes -> Int -> (Int, a)`; run it at offset 0 and take the
// value. Out-of-range reads (DataView throws) or `fail` become `Nothing`.
var $Elm$Kernel$Bytes$decode = F2(function (decoder, bytes) {
	try {
		return $Maybe$Just(A2(decoder, bytes, 0).b);
	} catch (e) {
		return $Maybe$Nothing;
	}
});
var $Elm$Kernel$Bytes$decodeFailure = F2(function () { throw 0; });

var $Elm$Kernel$Bytes$read_i8 = F2(function (bytes, offset) { return { $: '#2', a: offset + 1, b: bytes.getInt8(offset) }; });
var $Elm$Kernel$Bytes$read_i16 = F3(function (isLE, bytes, offset) { return { $: '#2', a: offset + 2, b: bytes.getInt16(offset, isLE) }; });
var $Elm$Kernel$Bytes$read_i32 = F3(function (isLE, bytes, offset) { return { $: '#2', a: offset + 4, b: bytes.getInt32(offset, isLE) }; });
var $Elm$Kernel$Bytes$read_u8 = F2(function (bytes, offset) { return { $: '#2', a: offset + 1, b: bytes.getUint8(offset) }; });
var $Elm$Kernel$Bytes$read_u16 = F3(function (isLE, bytes, offset) { return { $: '#2', a: offset + 2, b: bytes.getUint16(offset, isLE) }; });
var $Elm$Kernel$Bytes$read_u32 = F3(function (isLE, bytes, offset) { return { $: '#2', a: offset + 4, b: bytes.getUint32(offset, isLE) }; });
var $Elm$Kernel$Bytes$read_f32 = F3(function (isLE, bytes, offset) { return { $: '#2', a: offset + 4, b: bytes.getFloat32(offset, isLE) }; });
var $Elm$Kernel$Bytes$read_f64 = F3(function (isLE, bytes, offset) { return { $: '#2', a: offset + 8, b: bytes.getFloat64(offset, isLE) }; });
var $Elm$Kernel$Bytes$read_bytes = F3(function (len, bytes, offset) {
	return { $: '#2', a: offset + len, b: new DataView(bytes.buffer, bytes.byteOffset + offset, len) };
});
var $Elm$Kernel$Bytes$read_string = F3(function (len, bytes, offset) {
	var string = '';
	var end = offset + len;
	for (; offset < end;) {
		var byte = bytes.getUint8(offset++);
		string +=
			(byte < 128)
				? String.fromCharCode(byte)
				:
			((byte & 0xE0) === 0xC0)
				? String.fromCharCode((byte & 0x1F) << 6 | bytes.getUint8(offset++) & 0x3F)
				:
			((byte & 0xF0) === 0xE0)
				? String.fromCharCode(
					(byte & 0xF) << 12
					| (bytes.getUint8(offset++) & 0x3F) << 6
					| bytes.getUint8(offset++) & 0x3F)
				:
				(byte =
					((byte & 0x7) << 18
						| (bytes.getUint8(offset++) & 0x3F) << 12
						| (bytes.getUint8(offset++) & 0x3F) << 6
						| bytes.getUint8(offset++) & 0x3F) - 0x10000
				, String.fromCharCode(Math.floor(byte / 0x400) + 0xD800, byte % 0x400 + 0xDC00));
	}
	return { $: '#2', a: offset, b: string };
});

// The generated `Bytes.Encode.write` dispatches to these when it is present;
// `encode` above does not depend on them.
var $Elm$Kernel$Bytes$write_i8 = F3(function (mb, offset, n) { mb.setInt8(offset, n); return offset + 1; });
var $Elm$Kernel$Bytes$write_i16 = F4(function (mb, offset, n, isLE) { mb.setInt16(offset, n, isLE); return offset + 2; });
var $Elm$Kernel$Bytes$write_i32 = F4(function (mb, offset, n, isLE) { mb.setInt32(offset, n, isLE); return offset + 4; });
var $Elm$Kernel$Bytes$write_u8 = F3(function (mb, offset, n) { mb.setUint8(offset, n); return offset + 1; });
var $Elm$Kernel$Bytes$write_u16 = F4(function (mb, offset, n, isLE) { mb.setUint16(offset, n, isLE); return offset + 2; });
var $Elm$Kernel$Bytes$write_u32 = F4(function (mb, offset, n, isLE) { mb.setUint32(offset, n, isLE); return offset + 4; });
var $Elm$Kernel$Bytes$write_f32 = F4(function (mb, offset, n, isLE) { mb.setFloat32(offset, n, isLE); return offset + 4; });
var $Elm$Kernel$Bytes$write_f64 = F4(function (mb, offset, n, isLE) { mb.setFloat64(offset, n, isLE); return offset + 8; });
var $Elm$Kernel$Bytes$write_bytes = F3(function (mb, offset, bytes) { return _Bytes_writeBytes(mb, offset, bytes); });
var $Elm$Kernel$Bytes$write_string = F3(function (mb, offset, string) { return _Bytes_writeString(mb, offset, string); });

// BASICS — extras

var $Basics$isNaN = function (n) { return isNaN(n); };
var $Basics$isInfinite = function (n) { return n === Infinity || n === -Infinity; };
var $Basics$degrees = function (d) { return d * Math.PI / 180; };
var $Basics$radians = function (r) { return r; };
var $Basics$turns = function (t) { return t * 2 * Math.PI; };
var $Basics$toPolar = function (p) {
    return { $: '#2', a: Math.sqrt(p.a * p.a + p.b * p.b), b: Math.atan2(p.b, p.a) };
};
var $Basics$fromPolar = function (p) {
    return { $: '#2', a: p.a * Math.cos(p.b), b: p.a * Math.sin(p.b) };
};

// LIST — extras

var $List$sortWith = F2(function (compare, xs) {
    return _List_fromArray(_List_toArray(xs).sort(function (a, b) {
        var order = A2(compare, a, b);
        return order.$ === 'LT' ? -1 : order.$ === 'EQ' ? 0 : 1;
    }));
});
var $List$map3 = F4(function (f, xs, ys, zs) {
    var ax = _List_toArray(xs), ay = _List_toArray(ys), az = _List_toArray(zs);
    var n = Math.min(ax.length, ay.length, az.length);
    var out = new Array(n);
    for (var i = 0; i < n; i++) { out[i] = A3(f, ax[i], ay[i], az[i]); }
    return _List_fromArray(out);
});
var $List$map4 = F5(function (f, ws, xs, ys, zs) {
    var aw = _List_toArray(ws), ax = _List_toArray(xs), ay = _List_toArray(ys), az = _List_toArray(zs);
    var n = Math.min(aw.length, ax.length, ay.length, az.length);
    var out = new Array(n);
    for (var i = 0; i < n; i++) { out[i] = A4(f, aw[i], ax[i], ay[i], az[i]); }
    return _List_fromArray(out);
});
var $List$map5 = F6(function (f, vs, ws, xs, ys, zs) {
    var av = _List_toArray(vs), aw = _List_toArray(ws), ax = _List_toArray(xs), ay = _List_toArray(ys), az = _List_toArray(zs);
    var n = Math.min(av.length, aw.length, ax.length, ay.length, az.length);
    var out = new Array(n);
    for (var i = 0; i < n; i++) { out[i] = A5(f, av[i], aw[i], ax[i], ay[i], az[i]); }
    return _List_fromArray(out);
});

// STRING — extras

var $String$uncons = function (s) {
    if (s === '') { return $Maybe$Nothing; }
    var c = _String_charAt(s, 0);
    return $Maybe$Just({ $: '#2', a: _Utils_chr(c), b: s.slice(c.length) });
};
var $String$cons = F2(function (c, s) { return c.s + s; });
var $String$indexes = F2(function (sub, s) {
    if (sub === '') { return _List_Nil; }
    var out = [];
    var i = s.indexOf(sub);
    while (i > -1) { out.push(i); i = s.indexOf(sub, i + sub.length); }
    return _List_fromArray(out);
});
var $String$indices = $String$indexes;
var $String$any = F2(function (isGood, s) {
    for (var i = 0; i < s.length;) {
        var c = _String_charAt(s, i);
        i += c.length;
        if (isGood(_Utils_chr(c))) { return true; }
    }
    return false;
});
var $String$all = F2(function (isGood, s) {
    for (var i = 0; i < s.length;) {
        var c = _String_charAt(s, i);
        i += c.length;
        if (!isGood(_Utils_chr(c))) { return false; }
    }
    return true;
});
var $String$foldl = F3(function (f, acc, s) {
    for (var i = 0; i < s.length;) {
        var c = _String_charAt(s, i);
        i += c.length;
        acc = A2(f, _Utils_chr(c), acc);
    }
    return acc;
});
var $String$foldr = F3(function (f, acc, s) {
    for (var i = s.length; i > 0;) {
        var word = s.charCodeAt(--i);
        var c = s[i];
        if (0xDC00 <= word && word <= 0xDFFF && i > 0) { c = s[--i] + c; }
        acc = A2(f, _Utils_chr(c), acc);
    }
    return acc;
});

// CHAR — extras

var $Char$isAlphaNum = function (c) {
    var code = c.c;
    return (0x61 <= code && code <= 0x7A) || (code <= 0x5A && 0x41 <= code) || (code <= 0x39 && 0x30 <= code);
};
var $Char$isHexDigit = function (c) {
    var code = c.c;
    return (code <= 0x39 && 0x30 <= code) || (0x41 <= code && code <= 0x46) || (0x61 <= code && code <= 0x66);
};
var $Char$isOctDigit = function (c) { var code = c.c; return code <= 0x37 && 0x30 <= code; };

// MAYBE — extras

var $Maybe$map3 = F4(function (f, ma, mb, mc) {
    return ma.$ === 'Just' && mb.$ === 'Just' && mc.$ === 'Just'
        ? $Maybe$Just(A3(f, ma.a, mb.a, mc.a))
        : $Maybe$Nothing;
});
var $Maybe$map4 = F5(function (f, ma, mb, mc, md) {
    return ma.$ === 'Just' && mb.$ === 'Just' && mc.$ === 'Just' && md.$ === 'Just'
        ? $Maybe$Just(A4(f, ma.a, mb.a, mc.a, md.a))
        : $Maybe$Nothing;
});
var $Maybe$map5 = F6(function (f, ma, mb, mc, md, me) {
    return ma.$ === 'Just' && mb.$ === 'Just' && mc.$ === 'Just' && md.$ === 'Just' && me.$ === 'Just'
        ? $Maybe$Just(A5(f, ma.a, mb.a, mc.a, md.a, me.a))
        : $Maybe$Nothing;
});

// RESULT — extras

var $Result$map2 = F3(function (f, ra, rb) {
    if (ra.$ === 'Err') { return ra; }
    if (rb.$ === 'Err') { return rb; }
    return $Result$Ok(A2(f, ra.a, rb.a));
});
var $Result$map3 = F4(function (f, ra, rb, rc) {
    if (ra.$ === 'Err') { return ra; }
    if (rb.$ === 'Err') { return rb; }
    if (rc.$ === 'Err') { return rc; }
    return $Result$Ok(A3(f, ra.a, rb.a, rc.a));
});
var $Result$map4 = F5(function (f, ra, rb, rc, rd) {
    if (ra.$ === 'Err') { return ra; }
    if (rb.$ === 'Err') { return rb; }
    if (rc.$ === 'Err') { return rc; }
    if (rd.$ === 'Err') { return rd; }
    return $Result$Ok(A4(f, ra.a, rb.a, rc.a, rd.a));
});
var $Result$map5 = F6(function (f, ra, rb, rc, rd, re) {
    if (ra.$ === 'Err') { return ra; }
    if (rb.$ === 'Err') { return rb; }
    if (rc.$ === 'Err') { return rc; }
    if (rd.$ === 'Err') { return rd; }
    if (re.$ === 'Err') { return re; }
    return $Result$Ok(A5(f, ra.a, rb.a, rc.a, rd.a, re.a));
});

// DICT
//
// Faithful port of elm/core's red-black tree (Dict.elm): a node is
//   { $: 'RBNode_elm_builtin', clr, key, val, left, right }
// and the empty tree is the shared singleton `$Dict$empty` tagged
// 'RBEmpty_elm_builtin'. Colors are 0 = Red, 1 = Black (internal only;
// never surfaced — equality and Debug.toString convert to a sorted list).
// insert/remove are O(log n); in-order traversal yields sorted-by-key order.
// elm's `_elm_builtin` tags are collision-proof against user constructors.

var $Dict$empty = { $: 'RBEmpty_elm_builtin' };

function _Dict_node(clr, key, val, left, right) {
    return { $: 'RBNode_elm_builtin', clr: clr, key: key, val: val, left: left, right: right };
}

var $Dict$get = F2(function (targetKey, dict) {
    while (dict.$ === 'RBNode_elm_builtin') {
        var c = _Utils_cmp(targetKey, dict.key);
        if (c < 0) { dict = dict.left; }
        else if (c === 0) { return $Maybe$Just(dict.val); }
        else { dict = dict.right; }
    }
    return $Maybe$Nothing;
});
var $Dict$member = F2(function (key, dict) {
    while (dict.$ === 'RBNode_elm_builtin') {
        var c = _Utils_cmp(key, dict.key);
        if (c < 0) { dict = dict.left; }
        else if (c === 0) { return true; }
        else { dict = dict.right; }
    }
    return false;
});
function _Dict_sizeHelp(n, dict) {
    while (dict.$ === 'RBNode_elm_builtin') {
        n = _Dict_sizeHelp(n + 1, dict.right);
        dict = dict.left;
    }
    return n;
}
var $Dict$size = function (dict) { return _Dict_sizeHelp(0, dict); };
var $Dict$isEmpty = function (dict) { return dict.$ === 'RBEmpty_elm_builtin'; };

function _Dict_balance(color, key, value, left, right) {
    if (right.$ === 'RBNode_elm_builtin' && right.clr === 0) {
        if (left.$ === 'RBNode_elm_builtin' && left.clr === 0) {
            return _Dict_node(0, key, value,
                _Dict_node(1, left.key, left.val, left.left, left.right),
                _Dict_node(1, right.key, right.val, right.left, right.right));
        }
        return _Dict_node(color, right.key, right.val,
            _Dict_node(0, key, value, left, right.left), right.right);
    }
    if (left.$ === 'RBNode_elm_builtin' && left.clr === 0 &&
        left.left.$ === 'RBNode_elm_builtin' && left.left.clr === 0) {
        var ll = left.left;
        return _Dict_node(0, left.key, left.val,
            _Dict_node(1, ll.key, ll.val, ll.left, ll.right),
            _Dict_node(1, key, value, left.right, right));
    }
    return _Dict_node(color, key, value, left, right);
}
function _Dict_insertHelp(key, value, dict) {
    if (dict.$ === 'RBEmpty_elm_builtin') {
        return _Dict_node(0, key, value, $Dict$empty, $Dict$empty);
    }
    var c = _Utils_cmp(key, dict.key);
    if (c < 0) {
        return _Dict_balance(dict.clr, dict.key, dict.val, _Dict_insertHelp(key, value, dict.left), dict.right);
    } else if (c === 0) {
        return _Dict_node(dict.clr, dict.key, value, dict.left, dict.right);
    } else {
        return _Dict_balance(dict.clr, dict.key, dict.val, dict.left, _Dict_insertHelp(key, value, dict.right));
    }
}
var $Dict$insert = F3(function (key, value, dict) {
    var x = _Dict_insertHelp(key, value, dict);
    if (x.$ === 'RBNode_elm_builtin' && x.clr === 0) {
        return _Dict_node(1, x.key, x.val, x.left, x.right);
    }
    return x;
});
var $Dict$singleton = F2(function (key, value) {
    return _Dict_node(1, key, value, $Dict$empty, $Dict$empty);
});

function _Dict_moveRedLeft(dict) {
    var l = dict.left, r = dict.right;
    if (l.$ === 'RBNode_elm_builtin' && r.$ === 'RBNode_elm_builtin') {
        if (r.left.$ === 'RBNode_elm_builtin' && r.left.clr === 0) {
            var rl = r.left;
            return _Dict_node(0, rl.key, rl.val,
                _Dict_node(1, dict.key, dict.val, _Dict_node(0, l.key, l.val, l.left, l.right), rl.left),
                _Dict_node(1, r.key, r.val, rl.right, r.right));
        }
        return _Dict_node(1, dict.key, dict.val,
            _Dict_node(0, l.key, l.val, l.left, l.right),
            _Dict_node(0, r.key, r.val, r.left, r.right));
    }
    return dict;
}
function _Dict_moveRedRight(dict) {
    var l = dict.left, r = dict.right;
    if (l.$ === 'RBNode_elm_builtin' && r.$ === 'RBNode_elm_builtin') {
        if (l.left.$ === 'RBNode_elm_builtin' && l.left.clr === 0) {
            var ll = l.left;
            return _Dict_node(0, l.key, l.val,
                _Dict_node(1, ll.key, ll.val, ll.left, ll.right),
                _Dict_node(1, dict.key, dict.val, l.right, _Dict_node(0, r.key, r.val, r.left, r.right)));
        }
        return _Dict_node(1, dict.key, dict.val,
            _Dict_node(0, l.key, l.val, l.left, l.right),
            _Dict_node(0, r.key, r.val, r.left, r.right));
    }
    return dict;
}
function _Dict_getMin(dict) {
    while (dict.$ === 'RBNode_elm_builtin' && dict.left.$ === 'RBNode_elm_builtin') {
        dict = dict.left;
    }
    return dict;
}
function _Dict_removeMin(dict) {
    if (dict.$ === 'RBNode_elm_builtin' && dict.left.$ === 'RBNode_elm_builtin') {
        var left = dict.left;
        if (left.clr === 1) {
            if (left.left.$ === 'RBNode_elm_builtin' && left.left.clr === 0) {
                return _Dict_node(dict.clr, dict.key, dict.val, _Dict_removeMin(left), dict.right);
            }
            var m = _Dict_moveRedLeft(dict);
            if (m.$ === 'RBNode_elm_builtin') {
                return _Dict_balance(m.clr, m.key, m.val, _Dict_removeMin(m.left), m.right);
            }
            return $Dict$empty;
        }
        return _Dict_node(dict.clr, dict.key, dict.val, _Dict_removeMin(left), dict.right);
    }
    return $Dict$empty;
}
function _Dict_removeHelpPrepEQGT(dict, color, key, value, left, right) {
    if (left.$ === 'RBNode_elm_builtin' && left.clr === 0) {
        return _Dict_node(color, left.key, left.val, left.left,
            _Dict_node(0, key, value, left.right, right));
    }
    if (right.$ === 'RBNode_elm_builtin' && right.clr === 1 &&
        (right.left.$ === 'RBEmpty_elm_builtin' || (right.left.$ === 'RBNode_elm_builtin' && right.left.clr === 1))) {
        return _Dict_moveRedRight(dict);
    }
    return dict;
}
function _Dict_removeHelpEQGT(targetKey, dict) {
    if (dict.$ === 'RBNode_elm_builtin') {
        if (_Utils_cmp(targetKey, dict.key) === 0) {
            var mn = _Dict_getMin(dict.right);
            if (mn.$ === 'RBNode_elm_builtin') {
                return _Dict_balance(dict.clr, mn.key, mn.val, dict.left, _Dict_removeMin(dict.right));
            }
            return $Dict$empty;
        }
        return _Dict_balance(dict.clr, dict.key, dict.val, dict.left, _Dict_removeHelp(targetKey, dict.right));
    }
    return $Dict$empty;
}
function _Dict_removeHelp(targetKey, dict) {
    if (dict.$ === 'RBEmpty_elm_builtin') { return $Dict$empty; }
    if (_Utils_cmp(targetKey, dict.key) < 0) {
        var left = dict.left;
        if (left.$ === 'RBNode_elm_builtin' && left.clr === 1) {
            if (left.left.$ === 'RBNode_elm_builtin' && left.left.clr === 0) {
                return _Dict_node(dict.clr, dict.key, dict.val, _Dict_removeHelp(targetKey, left), dict.right);
            }
            var m = _Dict_moveRedLeft(dict);
            if (m.$ === 'RBNode_elm_builtin') {
                return _Dict_balance(m.clr, m.key, m.val, _Dict_removeHelp(targetKey, m.left), m.right);
            }
            return $Dict$empty;
        }
        return _Dict_node(dict.clr, dict.key, dict.val, _Dict_removeHelp(targetKey, left), dict.right);
    }
    return _Dict_removeHelpEQGT(targetKey,
        _Dict_removeHelpPrepEQGT(dict, dict.clr, dict.key, dict.val, dict.left, dict.right));
}
var $Dict$remove = F2(function (key, dict) {
    var x = _Dict_removeHelp(key, dict);
    if (x.$ === 'RBNode_elm_builtin' && x.clr === 0) {
        return _Dict_node(1, x.key, x.val, x.left, x.right);
    }
    return x;
});
// `Dict.update` in one walk where `alter` gives a value to keep (counting, the
// commonest use, always does): the walk is `insert`'s, and what is at the key
// is handed to `alter` at the bottom of it. Where `alter` gives `Nothing` the
// walk gives `null`, and `remove` does the work as it did.
function _Dict_updateHelp(key, alter, dict) {
    if (dict.$ === 'RBEmpty_elm_builtin') {
        var made = alter($Maybe$Nothing);
        return made.$ === 'Just' ? _Dict_node(0, key, made.a, $Dict$empty, $Dict$empty) : null;
    }
    var c = _Utils_cmp(key, dict.key);
    if (c === 0) {
        var next = alter($Maybe$Just(dict.val));
        return next.$ === 'Just' ? _Dict_node(dict.clr, dict.key, next.a, dict.left, dict.right) : null;
    }
    var under = _Dict_updateHelp(key, alter, c < 0 ? dict.left : dict.right);
    if (under === null) { return null; }
    return c < 0
        ? _Dict_balance(dict.clr, dict.key, dict.val, under, dict.right)
        : _Dict_balance(dict.clr, dict.key, dict.val, dict.left, under);
}
var $Dict$update = F3(function (targetKey, alter, dict) {
    var x = _Dict_updateHelp(targetKey, alter, dict);
    if (x === null) { return A2($Dict$remove, targetKey, dict); }
    if (x.$ === 'RBNode_elm_builtin' && x.clr === 0) {
        return _Dict_node(1, x.key, x.val, x.left, x.right);
    }
    return x;
});

// In-order (left, node, right) traversal → nodes sorted ascending by key.
function _Dict_toArray(dict) {
    var out = [];
    var stack = [];
    var node = dict;
    while (node.$ === 'RBNode_elm_builtin' || stack.length) {
        while (node.$ === 'RBNode_elm_builtin') { stack.push(node); node = node.left; }
        node = stack.pop();
        out.push(node);
        node = node.right;
    }
    return out;
}
var $Dict$keys = function (dict) {
    return _List_fromArray(_Dict_toArray(dict).map(function (n) { return n.key; }));
};
var $Dict$values = function (dict) {
    return _List_fromArray(_Dict_toArray(dict).map(function (n) { return n.val; }));
};
var $Dict$toList = function (dict) {
    return _List_fromArray(_Dict_toArray(dict).map(function (n) { return { $: '#2', a: n.key, b: n.val }; }));
};
var $Dict$fromList = function (assocs) {
    var dict = $Dict$empty;
    for (; assocs.$ === '::'; assocs = assocs.b) {
        var d = assocs.d;
        for (var i = assocs.o, n = d.length; i < n; i++) { dict = A3($Dict$insert, d[i].a, d[i].b, dict); }
    }
    return dict;
};
function _Dict_map(func, dict) {
    if (dict.$ === 'RBNode_elm_builtin') {
        return _Dict_node(dict.clr, dict.key, A2(func, dict.key, dict.val),
            _Dict_map(func, dict.left), _Dict_map(func, dict.right));
    }
    return dict;
}
var $Dict$map = F2(_Dict_map);
function _Dict_foldl(func, acc, dict) {
    while (dict.$ === 'RBNode_elm_builtin') {
        acc = A3(func, dict.key, dict.val, _Dict_foldl(func, acc, dict.left));
        dict = dict.right;
    }
    return acc;
}
var $Dict$foldl = F3(_Dict_foldl);
function _Dict_foldr(func, acc, dict) {
    while (dict.$ === 'RBNode_elm_builtin') {
        acc = A3(func, dict.key, dict.val, _Dict_foldr(func, acc, dict.right));
        dict = dict.left;
    }
    return acc;
}
var $Dict$foldr = F3(_Dict_foldr);
var $Dict$filter = F2(function (isGood, dict) {
    return _Dict_foldl(F3(function (k, v, d) {
        return A2(isGood, k, v) ? A3($Dict$insert, k, v, d) : d;
    }), $Dict$empty, dict);
});
var $Dict$partition = F2(function (isGood, dict) {
    return _Dict_foldl(F3(function (key, value, pair) {
        return A2(isGood, key, value)
            ? { $: '#2', a: A3($Dict$insert, key, value, pair.a), b: pair.b }
            : { $: '#2', a: pair.a, b: A3($Dict$insert, key, value, pair.b) };
    }), { $: '#2', a: $Dict$empty, b: $Dict$empty }, dict);
});
var $Dict$union = F2(function (t1, t2) {
    return _Dict_foldl($Dict$insert, t2, t1);
});
var $Dict$intersect = F2(function (t1, t2) {
    return A2($Dict$filter, F2(function (k, _v) { return A2($Dict$member, k, t2); }), t1);
});
var $Dict$diff = F2(function (t1, t2) {
    return _Dict_foldl(F3(function (k, v, t) { return A2($Dict$remove, k, t); }), t1, t2);
});
var $Dict$merge = F6(function (leftStep, bothStep, rightStep, leftDict, rightDict, initialResult) {
    var stepState = F3(function (rKey, rValue, acc) {
        var list = acc.a;
        var result = acc.b;
        while (list.$ === '::' && _Utils_cmp(_List_head(list).a, rKey) < 0) {
            var lh = _List_head(list);
            result = A3(leftStep, lh.a, lh.b, result);
            list = _List_tail(list);
        }
        if (list.$ !== '::') {
            return { $: '#2', a: list, b: A3(rightStep, rKey, rValue, result) };
        }
        if (_Utils_cmp(_List_head(list).a, rKey) > 0) {
            return { $: '#2', a: list, b: A3(rightStep, rKey, rValue, result) };
        }
        var lh2 = _List_head(list);
        return { $: '#2', a: _List_tail(list), b: A4(bothStep, lh2.a, lh2.b, rValue, result) };
    });
    var acc = _Dict_foldl(stepState, { $: '#2', a: $Dict$toList(leftDict), b: initialResult }, rightDict);
    var leftovers = acc.a;
    var result = acc.b;
    for (; leftovers.$ === '::'; leftovers = leftovers.b) {
        var d = leftovers.d;
        for (var i = leftovers.o, n = d.length; i < n; i++) { result = A3(leftStep, d[i].a, d[i].b, result); }
    }
    return result;
});

// SET — a Dict with unit values.

var $Set$empty = { $: 'Set_elm_builtin', d: $Dict$empty };
var $Set$singleton = function (key) { return { $: 'Set_elm_builtin', d: A2($Dict$singleton, key, 0) }; };
var $Set$insert = F2(function (key, set) { return { $: 'Set_elm_builtin', d: A3($Dict$insert, key, 0, set.d) }; });
var $Set$remove = F2(function (key, set) { return { $: 'Set_elm_builtin', d: A2($Dict$remove, key, set.d) }; });
var $Set$isEmpty = function (set) { return $Dict$isEmpty(set.d); };
var $Set$member = F2(function (key, set) { return A2($Dict$member, key, set.d); });
var $Set$size = function (set) { return $Dict$size(set.d); };
var $Set$toList = function (set) { return $Dict$keys(set.d); };
var $Set$fromList = function (xs) {
    var set = $Set$empty;
    for (; xs.$ === '::'; xs = xs.b) { var d = xs.d; for (var i = xs.o, n = d.length; i < n; i++) { set = A2($Set$insert, d[i], set); } }
    return set;
};
var $Set$map = F2(function (f, set) {
    return $Set$fromList(A2($List$map, f, $Set$toList(set)));
});
var $Set$foldl = F3(function (f, acc, set) {
    return A3($Dict$foldl, F3(function (k, _v, a) { return A2(f, k, a); }), acc, set.d);
});
var $Set$foldr = F3(function (f, acc, set) {
    return A3($Dict$foldr, F3(function (k, _v, a) { return A2(f, k, a); }), acc, set.d);
});
var $Set$filter = F2(function (isGood, set) {
    return { $: 'Set_elm_builtin', d: A2($Dict$filter, F2(function (k, _v) { return isGood(k); }), set.d) };
});
var $Set$partition = F2(function (isGood, set) {
    var pair = A2($Dict$partition, F2(function (k, _v) { return isGood(k); }), set.d);
    return { $: '#2', a: { $: 'Set_elm_builtin', d: pair.a }, b: { $: 'Set_elm_builtin', d: pair.b } };
});
var $Set$union = F2(function (a, b) { return { $: 'Set_elm_builtin', d: A2($Dict$union, a.d, b.d) }; });
var $Set$intersect = F2(function (a, b) { return { $: 'Set_elm_builtin', d: A2($Dict$intersect, a.d, b.d) }; });
var $Set$diff = F2(function (a, b) { return { $: 'Set_elm_builtin', d: A2($Dict$diff, a.d, b.d) }; });

// ARRAY — persistent bit-partitioned vector (Hickey trie), a faithful port of
// elm/core's Array + Elm.Kernel.JsArray. Representation matches elm exactly:
//   { $: 'Array_elm_builtin', a: len, b: startShift, c: tree, d: tail }
// where `tree` is a JS array of nodes ({$:'SubTree',a:tree} | {$:'Leaf',a:leaf})
// and `tail`/leaves are plain JS arrays of up to 32 elements.
//
// `get`/`set`/`push` touch only the root-to-leaf path (a handful of 32-wide
// nodes), so they are O(log32 n) — reads effectively O(1), and building by
// repeated push/set is O(n log n). The previous flat-array representation
// copied the whole array on every set/push, i.e. O(n^2) to build.
//
// Because every array of a given length has the same canonical tree shape and
// arrays are only ever built by these deterministic operations, structurally
// equal arrays are byte-identical objects, so generic `_Utils_eq` stays correct
// and needs no Array-specific case.

var _Array_shiftStep = 5;
var _Array_bitMask = 31;
var _Array_branchFactor = 32;
function _Array_tailIndex(len) { return (len >>> _Array_shiftStep) << _Array_shiftStep; }

// JsArray leaf/node helpers: copy-on-write over fixed-width plain JS arrays.
function _JsArray_singleton(v) { return [v]; }
function _JsArray_unsafeSet(i, v, a) {
    var len = a.length, out = new Array(len);
    for (var k = 0; k < len; k++) { out[k] = a[k]; }
    out[i] = v;
    return out;
}
function _JsArray_push(v, a) {
    var len = a.length, out = new Array(len + 1);
    for (var k = 0; k < len; k++) { out[k] = a[k]; }
    out[len] = v;
    return out;
}
function _JsArray_map(f, a) {
    var len = a.length, out = new Array(len);
    for (var k = 0; k < len; k++) { out[k] = f(a[k]); }
    return out;
}

var $Array$empty = { $: 'Array_elm_builtin', a: 0, b: _Array_shiftStep, c: [], d: [] };
var $Array$isEmpty = function (array) { return array.a === 0; };
var $Array$length = function (array) { return array.a; };

function _Array_getHelp(shift, index, tree) {
    while (true) {
        var node = tree[(index >>> shift) & _Array_bitMask];
        if (node.$ === 'SubTree') { shift -= _Array_shiftStep; tree = node.a; continue; }
        return node.a[index & _Array_bitMask]; // Leaf
    }
}
var $Array$get = F2(function (index, array) {
    if (index < 0 || index >= array.a) { return $Maybe$Nothing; }
    if (index >= _Array_tailIndex(array.a)) { return $Maybe$Just(array.d[index & _Array_bitMask]); }
    return $Maybe$Just(_Array_getHelp(array.b, index, array.c));
});

function _Array_setHelp(shift, index, value, tree) {
    var pos = (index >>> shift) & _Array_bitMask;
    var node = tree[pos];
    if (node.$ === 'SubTree') {
        return _JsArray_unsafeSet(pos,
            { $: 'SubTree', a: _Array_setHelp(shift - _Array_shiftStep, index, value, node.a) }, tree);
    }
    return _JsArray_unsafeSet(pos,
        { $: 'Leaf', a: _JsArray_unsafeSet(index & _Array_bitMask, value, node.a) }, tree);
}
var $Array$set = F3(function (index, value, array) {
    if (index < 0 || index >= array.a) { return array; }
    if (index >= _Array_tailIndex(array.a)) {
        return { $: 'Array_elm_builtin', a: array.a, b: array.b, c: array.c,
                 d: _JsArray_unsafeSet(index & _Array_bitMask, value, array.d) };
    }
    return { $: 'Array_elm_builtin', a: array.a, b: array.b,
             c: _Array_setHelp(array.b, index, value, array.c), d: array.d };
});

function _Array_insertTailInTree(shift, index, tail, tree) {
    var pos = (index >>> shift) & _Array_bitMask;
    if (pos >= tree.length) {
        if (shift === 5) { return _JsArray_push({ $: 'Leaf', a: tail }, tree); }
        return _JsArray_push(
            { $: 'SubTree', a: _Array_insertTailInTree(shift - _Array_shiftStep, index, tail, []) },
            tree);
    }
    var value = tree[pos];
    if (value.$ === 'SubTree') {
        return _JsArray_unsafeSet(pos,
            { $: 'SubTree', a: _Array_insertTailInTree(shift - _Array_shiftStep, index, tail, value.a) }, tree);
    }
    // Leaf: promote to a SubTree so the tail can be inserted below it.
    return _JsArray_unsafeSet(pos,
        { $: 'SubTree', a: _Array_insertTailInTree(shift - _Array_shiftStep, index, tail, _JsArray_singleton(value)) }, tree);
}
function _Array_unsafeReplaceTail(newTail, array) {
    var newArrayLen = array.a + (newTail.length - array.d.length);
    if (newTail.length === _Array_branchFactor) {
        if ((newArrayLen >>> _Array_shiftStep) > (1 << array.b)) {
            var newShift = array.b + _Array_shiftStep;
            var newTree = _Array_insertTailInTree(newShift, array.a, newTail,
                _JsArray_singleton({ $: 'SubTree', a: array.c }));
            return { $: 'Array_elm_builtin', a: newArrayLen, b: newShift, c: newTree, d: [] };
        }
        return { $: 'Array_elm_builtin', a: newArrayLen, b: array.b,
                 c: _Array_insertTailInTree(array.b, array.a, newTail, array.c), d: [] };
    }
    return { $: 'Array_elm_builtin', a: newArrayLen, b: array.b, c: array.c, d: newTail };
}
var $Array$push = F2(function (a, array) {
    return _Array_unsafeReplaceTail(_JsArray_push(a, array.d), array);
});

// foldl/foldr walk tree (left/right) then tail — matching elm's element order.
var $Array$foldl = F3(function (func, acc, array) {
    function go(node) {
        if (node.$ === 'SubTree') { var t = node.a; for (var i = 0; i < t.length; i++) { go(t[i]); } }
        else { var v = node.a; for (var j = 0; j < v.length; j++) { acc = A2(func, v[j], acc); } }
    }
    var tree = array.c;
    for (var i = 0; i < tree.length; i++) { go(tree[i]); }
    var tail = array.d;
    for (var k = 0; k < tail.length; k++) { acc = A2(func, tail[k], acc); }
    return acc;
});
var $Array$foldr = F3(function (func, acc, array) {
    var tail = array.d;
    for (var k = tail.length - 1; k >= 0; k--) { acc = A2(func, tail[k], acc); }
    function go(node) {
        if (node.$ === 'SubTree') { var t = node.a; for (var i = t.length - 1; i >= 0; i--) { go(t[i]); } }
        else { var v = node.a; for (var j = v.length - 1; j >= 0; j--) { acc = A2(func, v[j], acc); } }
    }
    var tree = array.c;
    for (var i = tree.length - 1; i >= 0; i--) { go(tree[i]); }
    return acc;
});

// Collect all elements into a plain JS array, in order.
function _Array_toJsArray(array) {
    var out = [];
    var tree = array.c;
    function go(node) {
        if (node.$ === 'SubTree') { var t = node.a; for (var i = 0; i < t.length; i++) { go(t[i]); } }
        else { var v = node.a; for (var j = 0; j < v.length; j++) { out.push(v[j]); } }
    }
    for (var i = 0; i < tree.length; i++) { go(tree[i]); }
    var tail = array.d;
    for (var k = 0; k < tail.length; k++) { out.push(tail[k]); }
    return out;
}
// Build a (canonical) array from a plain JS array via repeated push.
function _Array_fromJsArray(items) {
    var array = $Array$empty;
    for (var i = 0; i < items.length; i++) { array = A2($Array$push, items[i], array); }
    return array;
}

var $Array$initialize = F2(function (len, fn) {
    if (len <= 0) { return $Array$empty; }
    var array = $Array$empty;
    for (var i = 0; i < len; i++) { array = A2($Array$push, fn(i), array); }
    return array;
});
var $Array$repeat = F2(function (n, e) {
    var array = $Array$empty;
    for (var i = 0; i < n; i++) { array = A2($Array$push, e, array); }
    return array;
});
var $Array$fromList = function (list) {
    var arr = _List_toArray(list);
    var array = $Array$empty;
    for (var i = 0; i < arr.length; i++) { array = A2($Array$push, arr[i], array); }
    return array;
};
var $Array$toList = function (array) {
    return _List_fromArray(_Array_toJsArray(array));
};
var $Array$toIndexedList = function (array) {
    var items = _Array_toJsArray(array);
    var out = new Array(items.length);
    for (var i = 0; i < items.length; i++) { out[i] = { $: '#2', a: i, b: items[i] }; }
    return _List_fromArray(out);
};
var $Array$map = F2(function (func, array) {
    function goNode(node) {
        return node.$ === 'SubTree'
            ? { $: 'SubTree', a: _JsArray_map(goNode, node.a) }
            : { $: 'Leaf', a: _JsArray_map(func, node.a) };
    }
    return { $: 'Array_elm_builtin', a: array.a, b: array.b,
             c: _JsArray_map(goNode, array.c), d: _JsArray_map(func, array.d) };
});
var $Array$indexedMap = F2(function (func, array) {
    var items = _Array_toJsArray(array);
    var out = new Array(items.length);
    for (var i = 0; i < items.length; i++) { out[i] = A2(func, i, items[i]); }
    return _Array_fromJsArray(out);
});
var $Array$filter = F2(function (isGood, array) {
    var items = _Array_toJsArray(array);
    var out = [];
    for (var i = 0; i < items.length; i++) { if (isGood(items[i])) { out.push(items[i]); } }
    return _Array_fromJsArray(out);
});
var $Array$append = F2(function (a, b) {
    // Push b's elements onto a — O(len(b) * log n), never re-copying a. (Copying
    // a whole would make repeated small appends O(n^2), the elm-flate hot path.)
    var items = _Array_toJsArray(b);
    var array = a;
    for (var i = 0; i < items.length; i++) { array = A2($Array$push, items[i], array); }
    return array;
});
var $Array$slice = F3(function (from, to, array) {
    var len = array.a;
    from = from < 0 ? Math.max(len + from, 0) : Math.min(from, len);
    to = to < 0 ? Math.max(len + to, 0) : Math.min(to, len);
    if (from >= to) { return $Array$empty; }
    return _Array_fromJsArray(_Array_toJsArray(array).slice(from, to));
});

// BITWISE

var $Bitwise$and = F2(function (a, b) { return a & b; });
var $Bitwise$or = F2(function (a, b) { return a | b; });
var $Bitwise$xor = F2(function (a, b) { return a ^ b; });
var $Bitwise$complement = function (a) { return ~a; };
var $Bitwise$shiftLeftBy = F2(function (offset, a) { return a << offset; });
var $Bitwise$shiftRightBy = F2(function (offset, a) { return a >> offset; });
var $Bitwise$shiftRightZfBy = F2(function (offset, a) { return a >>> offset; });

// LINEAR ALGEBRA (elm-explorations/linear-algebra Elm.Kernel.MJS) — pure
// vector/matrix math (Float64Array), no GPU. Ported verbatim; elm's `__$`
// record fields become alm's plain field names and `__Maybe_*` its Maybe.

// Vector2

var _MJS_v2 = F2(function(x, y) {
    return new Float64Array([x, y]);
});

var _MJS_v2getX = function(a) {
    return a[0];
};

var _MJS_v2getY = function(a) {
    return a[1];
};

var _MJS_v2setX = F2(function(x, a) {
    return new Float64Array([x, a[1]]);
});

var _MJS_v2setY = F2(function(y, a) {
    return new Float64Array([a[0], y]);
});

var _MJS_v2toRecord = function(a) {
    return { x: a[0], y: a[1] };
};

var _MJS_v2fromRecord = function(r) {
    return new Float64Array([r.x, r.y]);
};

var _MJS_v2add = F2(function(a, b) {
    var r = new Float64Array(2);
    r[0] = a[0] + b[0];
    r[1] = a[1] + b[1];
    return r;
});

var _MJS_v2sub = F2(function(a, b) {
    var r = new Float64Array(2);
    r[0] = a[0] - b[0];
    r[1] = a[1] - b[1];
    return r;
});

var _MJS_v2negate = function(a) {
    var r = new Float64Array(2);
    r[0] = -a[0];
    r[1] = -a[1];
    return r;
};

var _MJS_v2direction = F2(function(a, b) {
    var r = new Float64Array(2);
    r[0] = a[0] - b[0];
    r[1] = a[1] - b[1];
    var im = 1.0 / _MJS_v2lengthLocal(r);
    r[0] = r[0] * im;
    r[1] = r[1] * im;
    return r;
});

function _MJS_v2lengthLocal(a) {
    return Math.sqrt(a[0] * a[0] + a[1] * a[1]);
}
var _MJS_v2length = _MJS_v2lengthLocal;

var _MJS_v2lengthSquared = function(a) {
    return a[0] * a[0] + a[1] * a[1];
};

var _MJS_v2distance = F2(function(a, b) {
    var dx = a[0] - b[0];
    var dy = a[1] - b[1];
    return Math.sqrt(dx * dx + dy * dy);
});

var _MJS_v2distanceSquared = F2(function(a, b) {
    var dx = a[0] - b[0];
    var dy = a[1] - b[1];
    return dx * dx + dy * dy;
});

var _MJS_v2normalize = function(a) {
    var r = new Float64Array(2);
    var im = 1.0 / _MJS_v2lengthLocal(a);
    r[0] = a[0] * im;
    r[1] = a[1] * im;
    return r;
};

var _MJS_v2scale = F2(function(k, a) {
    var r = new Float64Array(2);
    r[0] = a[0] * k;
    r[1] = a[1] * k;
    return r;
});

var _MJS_v2dot = F2(function(a, b) {
    return a[0] * b[0] + a[1] * b[1];
});

// Vector3

var _MJS_v3temp1Local = new Float64Array(3);
var _MJS_v3temp2Local = new Float64Array(3);
var _MJS_v3temp3Local = new Float64Array(3);

var _MJS_v3 = F3(function(x, y, z) {
    return new Float64Array([x, y, z]);
});

var _MJS_v3getX = function(a) {
    return a[0];
};

var _MJS_v3getY = function(a) {
    return a[1];
};

var _MJS_v3getZ = function(a) {
    return a[2];
};

var _MJS_v3setX = F2(function(x, a) {
    return new Float64Array([x, a[1], a[2]]);
});

var _MJS_v3setY = F2(function(y, a) {
    return new Float64Array([a[0], y, a[2]]);
});

var _MJS_v3setZ = F2(function(z, a) {
    return new Float64Array([a[0], a[1], z]);
});

var _MJS_v3toRecord = function(a) {
    return { x: a[0], y: a[1], z: a[2] };
};

var _MJS_v3fromRecord = function(r) {
    return new Float64Array([r.x, r.y, r.z]);
};

var _MJS_v3add = F2(function(a, b) {
    var r = new Float64Array(3);
    r[0] = a[0] + b[0];
    r[1] = a[1] + b[1];
    r[2] = a[2] + b[2];
    return r;
});

function _MJS_v3subLocal(a, b, r) {
    if (r === undefined) {
        r = new Float64Array(3);
    }
    r[0] = a[0] - b[0];
    r[1] = a[1] - b[1];
    r[2] = a[2] - b[2];
    return r;
}
var _MJS_v3sub = F2(_MJS_v3subLocal);

var _MJS_v3negate = function(a) {
    var r = new Float64Array(3);
    r[0] = -a[0];
    r[1] = -a[1];
    r[2] = -a[2];
    return r;
};

function _MJS_v3directionLocal(a, b, r) {
    if (r === undefined) {
        r = new Float64Array(3);
    }
    return _MJS_v3normalizeLocal(_MJS_v3subLocal(a, b, r), r);
}
var _MJS_v3direction = F2(_MJS_v3directionLocal);

function _MJS_v3lengthLocal(a) {
    return Math.sqrt(a[0] * a[0] + a[1] * a[1] + a[2] * a[2]);
}
var _MJS_v3length = _MJS_v3lengthLocal;

var _MJS_v3lengthSquared = function(a) {
    return a[0] * a[0] + a[1] * a[1] + a[2] * a[2];
};

var _MJS_v3distance = F2(function(a, b) {
    var dx = a[0] - b[0];
    var dy = a[1] - b[1];
    var dz = a[2] - b[2];
    return Math.sqrt(dx * dx + dy * dy + dz * dz);
});

var _MJS_v3distanceSquared = F2(function(a, b) {
    var dx = a[0] - b[0];
    var dy = a[1] - b[1];
    var dz = a[2] - b[2];
    return dx * dx + dy * dy + dz * dz;
});

function _MJS_v3normalizeLocal(a, r) {
    if (r === undefined) {
        r = new Float64Array(3);
    }
    var im = 1.0 / _MJS_v3lengthLocal(a);
    r[0] = a[0] * im;
    r[1] = a[1] * im;
    r[2] = a[2] * im;
    return r;
}
var _MJS_v3normalize = _MJS_v3normalizeLocal;

var _MJS_v3scale = F2(function(k, a) {
    return new Float64Array([a[0] * k, a[1] * k, a[2] * k]);
});

var _MJS_v3dotLocal = function(a, b) {
    return a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
};
var _MJS_v3dot = F2(_MJS_v3dotLocal);

function _MJS_v3crossLocal(a, b, r) {
    if (r === undefined) {
        r = new Float64Array(3);
    }
    r[0] = a[1] * b[2] - a[2] * b[1];
    r[1] = a[2] * b[0] - a[0] * b[2];
    r[2] = a[0] * b[1] - a[1] * b[0];
    return r;
}
var _MJS_v3cross = F2(_MJS_v3crossLocal);

var _MJS_v3mul4x4 = F2(function(m, v) {
    var w;
    var tmp = _MJS_v3temp1Local;
    var r = new Float64Array(3);

    tmp[0] = m[3];
    tmp[1] = m[7];
    tmp[2] = m[11];
    w = _MJS_v3dotLocal(v, tmp) + m[15];
    tmp[0] = m[0];
    tmp[1] = m[4];
    tmp[2] = m[8];
    r[0] = (_MJS_v3dotLocal(v, tmp) + m[12]) / w;
    tmp[0] = m[1];
    tmp[1] = m[5];
    tmp[2] = m[9];
    r[1] = (_MJS_v3dotLocal(v, tmp) + m[13]) / w;
    tmp[0] = m[2];
    tmp[1] = m[6];
    tmp[2] = m[10];
    r[2] = (_MJS_v3dotLocal(v, tmp) + m[14]) / w;
    return r;
});

// Vector4

var _MJS_v4 = F4(function(x, y, z, w) {
    return new Float64Array([x, y, z, w]);
});

var _MJS_v4getX = function(a) {
    return a[0];
};

var _MJS_v4getY = function(a) {
    return a[1];
};

var _MJS_v4getZ = function(a) {
    return a[2];
};

var _MJS_v4getW = function(a) {
    return a[3];
};

var _MJS_v4setX = F2(function(x, a) {
    return new Float64Array([x, a[1], a[2], a[3]]);
});

var _MJS_v4setY = F2(function(y, a) {
    return new Float64Array([a[0], y, a[2], a[3]]);
});

var _MJS_v4setZ = F2(function(z, a) {
    return new Float64Array([a[0], a[1], z, a[3]]);
});

var _MJS_v4setW = F2(function(w, a) {
    return new Float64Array([a[0], a[1], a[2], w]);
});

var _MJS_v4toRecord = function(a) {
    return { x: a[0], y: a[1], z: a[2], w: a[3] };
};

var _MJS_v4fromRecord = function(r) {
    return new Float64Array([r.x, r.y, r.z, r.w]);
};

var _MJS_v4add = F2(function(a, b) {
    var r = new Float64Array(4);
    r[0] = a[0] + b[0];
    r[1] = a[1] + b[1];
    r[2] = a[2] + b[2];
    r[3] = a[3] + b[3];
    return r;
});

var _MJS_v4sub = F2(function(a, b) {
    var r = new Float64Array(4);
    r[0] = a[0] - b[0];
    r[1] = a[1] - b[1];
    r[2] = a[2] - b[2];
    r[3] = a[3] - b[3];
    return r;
});

var _MJS_v4negate = function(a) {
    var r = new Float64Array(4);
    r[0] = -a[0];
    r[1] = -a[1];
    r[2] = -a[2];
    r[3] = -a[3];
    return r;
};

var _MJS_v4direction = F2(function(a, b) {
    var r = new Float64Array(4);
    r[0] = a[0] - b[0];
    r[1] = a[1] - b[1];
    r[2] = a[2] - b[2];
    r[3] = a[3] - b[3];
    var im = 1.0 / _MJS_v4lengthLocal(r);
    r[0] = r[0] * im;
    r[1] = r[1] * im;
    r[2] = r[2] * im;
    r[3] = r[3] * im;
    return r;
});

function _MJS_v4lengthLocal(a) {
    return Math.sqrt(a[0] * a[0] + a[1] * a[1] + a[2] * a[2] + a[3] * a[3]);
}
var _MJS_v4length = _MJS_v4lengthLocal;

var _MJS_v4lengthSquared = function(a) {
    return a[0] * a[0] + a[1] * a[1] + a[2] * a[2] + a[3] * a[3];
};

var _MJS_v4distance = F2(function(a, b) {
    var dx = a[0] - b[0];
    var dy = a[1] - b[1];
    var dz = a[2] - b[2];
    var dw = a[3] - b[3];
    return Math.sqrt(dx * dx + dy * dy + dz * dz + dw * dw);
});

var _MJS_v4distanceSquared = F2(function(a, b) {
    var dx = a[0] - b[0];
    var dy = a[1] - b[1];
    var dz = a[2] - b[2];
    var dw = a[3] - b[3];
    return dx * dx + dy * dy + dz * dz + dw * dw;
});

var _MJS_v4normalize = function(a) {
    var r = new Float64Array(4);
    var im = 1.0 / _MJS_v4lengthLocal(a);
    r[0] = a[0] * im;
    r[1] = a[1] * im;
    r[2] = a[2] * im;
    r[3] = a[3] * im;
    return r;
};

var _MJS_v4scale = F2(function(k, a) {
    var r = new Float64Array(4);
    r[0] = a[0] * k;
    r[1] = a[1] * k;
    r[2] = a[2] * k;
    r[3] = a[3] * k;
    return r;
});

var _MJS_v4dot = F2(function(a, b) {
    return a[0] * b[0] + a[1] * b[1] + a[2] * b[2] + a[3] * b[3];
});

// Matrix4

var _MJS_m4x4temp1Local = new Float64Array(16);
var _MJS_m4x4temp2Local = new Float64Array(16);

var _MJS_m4x4identity = new Float64Array([
    1.0, 0.0, 0.0, 0.0,
    0.0, 1.0, 0.0, 0.0,
    0.0, 0.0, 1.0, 0.0,
    0.0, 0.0, 0.0, 1.0
]);

var _MJS_m4x4fromRecord = function(r) {
    var m = new Float64Array(16);
    m[0] = r.m11;
    m[1] = r.m21;
    m[2] = r.m31;
    m[3] = r.m41;
    m[4] = r.m12;
    m[5] = r.m22;
    m[6] = r.m32;
    m[7] = r.m42;
    m[8] = r.m13;
    m[9] = r.m23;
    m[10] = r.m33;
    m[11] = r.m43;
    m[12] = r.m14;
    m[13] = r.m24;
    m[14] = r.m34;
    m[15] = r.m44;
    return m;
};

var _MJS_m4x4toRecord = function(m) {
    return {
        m11: m[0], m21: m[1], m31: m[2], m41: m[3],
        m12: m[4], m22: m[5], m32: m[6], m42: m[7],
        m13: m[8], m23: m[9], m33: m[10], m43: m[11],
        m14: m[12], m24: m[13], m34: m[14], m44: m[15]
    };
};

var _MJS_m4x4inverse = function(m) {
    var r = new Float64Array(16);

    r[0] = m[5] * m[10] * m[15] - m[5] * m[11] * m[14] - m[9] * m[6] * m[15] +
        m[9] * m[7] * m[14] + m[13] * m[6] * m[11] - m[13] * m[7] * m[10];
    r[4] = -m[4] * m[10] * m[15] + m[4] * m[11] * m[14] + m[8] * m[6] * m[15] -
        m[8] * m[7] * m[14] - m[12] * m[6] * m[11] + m[12] * m[7] * m[10];
    r[8] = m[4] * m[9] * m[15] - m[4] * m[11] * m[13] - m[8] * m[5] * m[15] +
        m[8] * m[7] * m[13] + m[12] * m[5] * m[11] - m[12] * m[7] * m[9];
    r[12] = -m[4] * m[9] * m[14] + m[4] * m[10] * m[13] + m[8] * m[5] * m[14] -
        m[8] * m[6] * m[13] - m[12] * m[5] * m[10] + m[12] * m[6] * m[9];
    r[1] = -m[1] * m[10] * m[15] + m[1] * m[11] * m[14] + m[9] * m[2] * m[15] -
        m[9] * m[3] * m[14] - m[13] * m[2] * m[11] + m[13] * m[3] * m[10];
    r[5] = m[0] * m[10] * m[15] - m[0] * m[11] * m[14] - m[8] * m[2] * m[15] +
        m[8] * m[3] * m[14] + m[12] * m[2] * m[11] - m[12] * m[3] * m[10];
    r[9] = -m[0] * m[9] * m[15] + m[0] * m[11] * m[13] + m[8] * m[1] * m[15] -
        m[8] * m[3] * m[13] - m[12] * m[1] * m[11] + m[12] * m[3] * m[9];
    r[13] = m[0] * m[9] * m[14] - m[0] * m[10] * m[13] - m[8] * m[1] * m[14] +
        m[8] * m[2] * m[13] + m[12] * m[1] * m[10] - m[12] * m[2] * m[9];
    r[2] = m[1] * m[6] * m[15] - m[1] * m[7] * m[14] - m[5] * m[2] * m[15] +
        m[5] * m[3] * m[14] + m[13] * m[2] * m[7] - m[13] * m[3] * m[6];
    r[6] = -m[0] * m[6] * m[15] + m[0] * m[7] * m[14] + m[4] * m[2] * m[15] -
        m[4] * m[3] * m[14] - m[12] * m[2] * m[7] + m[12] * m[3] * m[6];
    r[10] = m[0] * m[5] * m[15] - m[0] * m[7] * m[13] - m[4] * m[1] * m[15] +
        m[4] * m[3] * m[13] + m[12] * m[1] * m[7] - m[12] * m[3] * m[5];
    r[14] = -m[0] * m[5] * m[14] + m[0] * m[6] * m[13] + m[4] * m[1] * m[14] -
        m[4] * m[2] * m[13] - m[12] * m[1] * m[6] + m[12] * m[2] * m[5];
    r[3] = -m[1] * m[6] * m[11] + m[1] * m[7] * m[10] + m[5] * m[2] * m[11] -
        m[5] * m[3] * m[10] - m[9] * m[2] * m[7] + m[9] * m[3] * m[6];
    r[7] = m[0] * m[6] * m[11] - m[0] * m[7] * m[10] - m[4] * m[2] * m[11] +
        m[4] * m[3] * m[10] + m[8] * m[2] * m[7] - m[8] * m[3] * m[6];
    r[11] = -m[0] * m[5] * m[11] + m[0] * m[7] * m[9] + m[4] * m[1] * m[11] -
        m[4] * m[3] * m[9] - m[8] * m[1] * m[7] + m[8] * m[3] * m[5];
    r[15] = m[0] * m[5] * m[10] - m[0] * m[6] * m[9] - m[4] * m[1] * m[10] +
        m[4] * m[2] * m[9] + m[8] * m[1] * m[6] - m[8] * m[2] * m[5];

    var det = m[0] * r[0] + m[1] * r[4] + m[2] * r[8] + m[3] * r[12];

    if (det === 0) {
        return $Maybe$Nothing;
    }

    det = 1.0 / det;

    for (var i = 0; i < 16; i = i + 1) {
        r[i] = r[i] * det;
    }

    return $Maybe$Just(r);
};

var _MJS_m4x4inverseOrthonormal = function(m) {
    var r = _MJS_m4x4transposeLocal(m);
    var t = [m[12], m[13], m[14]];
    r[3] = r[7] = r[11] = 0;
    r[12] = -_MJS_v3dotLocal([r[0], r[4], r[8]], t);
    r[13] = -_MJS_v3dotLocal([r[1], r[5], r[9]], t);
    r[14] = -_MJS_v3dotLocal([r[2], r[6], r[10]], t);
    return r;
};

function _MJS_m4x4makeFrustumLocal(left, right, bottom, top, znear, zfar) {
    var r = new Float64Array(16);

    r[0] = 2 * znear / (right - left);
    r[1] = 0;
    r[2] = 0;
    r[3] = 0;
    r[4] = 0;
    r[5] = 2 * znear / (top - bottom);
    r[6] = 0;
    r[7] = 0;
    r[8] = (right + left) / (right - left);
    r[9] = (top + bottom) / (top - bottom);
    r[10] = -(zfar + znear) / (zfar - znear);
    r[11] = -1;
    r[12] = 0;
    r[13] = 0;
    r[14] = -2 * zfar * znear / (zfar - znear);
    r[15] = 0;

    return r;
}
var _MJS_m4x4makeFrustum = F6(_MJS_m4x4makeFrustumLocal);

var _MJS_m4x4makePerspective = F4(function(fovy, aspect, znear, zfar) {
    var ymax = znear * Math.tan(fovy * Math.PI / 360.0);
    var ymin = -ymax;
    var xmin = ymin * aspect;
    var xmax = ymax * aspect;

    return _MJS_m4x4makeFrustumLocal(xmin, xmax, ymin, ymax, znear, zfar);
});

function _MJS_m4x4makeOrthoLocal(left, right, bottom, top, znear, zfar) {
    var r = new Float64Array(16);

    r[0] = 2 / (right - left);
    r[1] = 0;
    r[2] = 0;
    r[3] = 0;
    r[4] = 0;
    r[5] = 2 / (top - bottom);
    r[6] = 0;
    r[7] = 0;
    r[8] = 0;
    r[9] = 0;
    r[10] = -2 / (zfar - znear);
    r[11] = 0;
    r[12] = -(right + left) / (right - left);
    r[13] = -(top + bottom) / (top - bottom);
    r[14] = -(zfar + znear) / (zfar - znear);
    r[15] = 1;

    return r;
}
var _MJS_m4x4makeOrtho = F6(_MJS_m4x4makeOrthoLocal);

var _MJS_m4x4makeOrtho2D = F4(function(left, right, bottom, top) {
    return _MJS_m4x4makeOrthoLocal(left, right, bottom, top, -1, 1);
});

function _MJS_m4x4mulLocal(a, b) {
    var r = new Float64Array(16);
    var a11 = a[0];
    var a21 = a[1];
    var a31 = a[2];
    var a41 = a[3];
    var a12 = a[4];
    var a22 = a[5];
    var a32 = a[6];
    var a42 = a[7];
    var a13 = a[8];
    var a23 = a[9];
    var a33 = a[10];
    var a43 = a[11];
    var a14 = a[12];
    var a24 = a[13];
    var a34 = a[14];
    var a44 = a[15];
    var b11 = b[0];
    var b21 = b[1];
    var b31 = b[2];
    var b41 = b[3];
    var b12 = b[4];
    var b22 = b[5];
    var b32 = b[6];
    var b42 = b[7];
    var b13 = b[8];
    var b23 = b[9];
    var b33 = b[10];
    var b43 = b[11];
    var b14 = b[12];
    var b24 = b[13];
    var b34 = b[14];
    var b44 = b[15];

    r[0] = a11 * b11 + a12 * b21 + a13 * b31 + a14 * b41;
    r[1] = a21 * b11 + a22 * b21 + a23 * b31 + a24 * b41;
    r[2] = a31 * b11 + a32 * b21 + a33 * b31 + a34 * b41;
    r[3] = a41 * b11 + a42 * b21 + a43 * b31 + a44 * b41;
    r[4] = a11 * b12 + a12 * b22 + a13 * b32 + a14 * b42;
    r[5] = a21 * b12 + a22 * b22 + a23 * b32 + a24 * b42;
    r[6] = a31 * b12 + a32 * b22 + a33 * b32 + a34 * b42;
    r[7] = a41 * b12 + a42 * b22 + a43 * b32 + a44 * b42;
    r[8] = a11 * b13 + a12 * b23 + a13 * b33 + a14 * b43;
    r[9] = a21 * b13 + a22 * b23 + a23 * b33 + a24 * b43;
    r[10] = a31 * b13 + a32 * b23 + a33 * b33 + a34 * b43;
    r[11] = a41 * b13 + a42 * b23 + a43 * b33 + a44 * b43;
    r[12] = a11 * b14 + a12 * b24 + a13 * b34 + a14 * b44;
    r[13] = a21 * b14 + a22 * b24 + a23 * b34 + a24 * b44;
    r[14] = a31 * b14 + a32 * b24 + a33 * b34 + a34 * b44;
    r[15] = a41 * b14 + a42 * b24 + a43 * b34 + a44 * b44;

    return r;
}
var _MJS_m4x4mul = F2(_MJS_m4x4mulLocal);

var _MJS_m4x4mulAffine = F2(function(a, b) {
    var r = new Float64Array(16);
    var a11 = a[0];
    var a21 = a[1];
    var a31 = a[2];
    var a12 = a[4];
    var a22 = a[5];
    var a32 = a[6];
    var a13 = a[8];
    var a23 = a[9];
    var a33 = a[10];
    var a14 = a[12];
    var a24 = a[13];
    var a34 = a[14];

    var b11 = b[0];
    var b21 = b[1];
    var b31 = b[2];
    var b12 = b[4];
    var b22 = b[5];
    var b32 = b[6];
    var b13 = b[8];
    var b23 = b[9];
    var b33 = b[10];
    var b14 = b[12];
    var b24 = b[13];
    var b34 = b[14];

    r[0] = a11 * b11 + a12 * b21 + a13 * b31;
    r[1] = a21 * b11 + a22 * b21 + a23 * b31;
    r[2] = a31 * b11 + a32 * b21 + a33 * b31;
    r[3] = 0;
    r[4] = a11 * b12 + a12 * b22 + a13 * b32;
    r[5] = a21 * b12 + a22 * b22 + a23 * b32;
    r[6] = a31 * b12 + a32 * b22 + a33 * b32;
    r[7] = 0;
    r[8] = a11 * b13 + a12 * b23 + a13 * b33;
    r[9] = a21 * b13 + a22 * b23 + a23 * b33;
    r[10] = a31 * b13 + a32 * b23 + a33 * b33;
    r[11] = 0;
    r[12] = a11 * b14 + a12 * b24 + a13 * b34 + a14;
    r[13] = a21 * b14 + a22 * b24 + a23 * b34 + a24;
    r[14] = a31 * b14 + a32 * b24 + a33 * b34 + a34;
    r[15] = 1;

    return r;
});

var _MJS_m4x4makeRotate = F2(function(angle, axis) {
    var r = new Float64Array(16);
    axis = _MJS_v3normalizeLocal(axis, _MJS_v3temp1Local);
    var x = axis[0];
    var y = axis[1];
    var z = axis[2];
    var c = Math.cos(angle);
    var c1 = 1 - c;
    var s = Math.sin(angle);

    r[0] = x * x * c1 + c;
    r[1] = y * x * c1 + z * s;
    r[2] = z * x * c1 - y * s;
    r[3] = 0;
    r[4] = x * y * c1 - z * s;
    r[5] = y * y * c1 + c;
    r[6] = y * z * c1 + x * s;
    r[7] = 0;
    r[8] = x * z * c1 + y * s;
    r[9] = y * z * c1 - x * s;
    r[10] = z * z * c1 + c;
    r[11] = 0;
    r[12] = 0;
    r[13] = 0;
    r[14] = 0;
    r[15] = 1;

    return r;
});

var _MJS_m4x4rotate = F3(function(angle, axis, m) {
    var r = new Float64Array(16);
    var im = 1.0 / _MJS_v3lengthLocal(axis);
    var x = axis[0] * im;
    var y = axis[1] * im;
    var z = axis[2] * im;
    var c = Math.cos(angle);
    var c1 = 1 - c;
    var s = Math.sin(angle);
    var xs = x * s;
    var ys = y * s;
    var zs = z * s;
    var xyc1 = x * y * c1;
    var xzc1 = x * z * c1;
    var yzc1 = y * z * c1;
    var t11 = x * x * c1 + c;
    var t21 = xyc1 + zs;
    var t31 = xzc1 - ys;
    var t12 = xyc1 - zs;
    var t22 = y * y * c1 + c;
    var t32 = yzc1 + xs;
    var t13 = xzc1 + ys;
    var t23 = yzc1 - xs;
    var t33 = z * z * c1 + c;
    var m11 = m[0], m21 = m[1], m31 = m[2], m41 = m[3];
    var m12 = m[4], m22 = m[5], m32 = m[6], m42 = m[7];
    var m13 = m[8], m23 = m[9], m33 = m[10], m43 = m[11];
    var m14 = m[12], m24 = m[13], m34 = m[14], m44 = m[15];

    r[0] = m11 * t11 + m12 * t21 + m13 * t31;
    r[1] = m21 * t11 + m22 * t21 + m23 * t31;
    r[2] = m31 * t11 + m32 * t21 + m33 * t31;
    r[3] = m41 * t11 + m42 * t21 + m43 * t31;
    r[4] = m11 * t12 + m12 * t22 + m13 * t32;
    r[5] = m21 * t12 + m22 * t22 + m23 * t32;
    r[6] = m31 * t12 + m32 * t22 + m33 * t32;
    r[7] = m41 * t12 + m42 * t22 + m43 * t32;
    r[8] = m11 * t13 + m12 * t23 + m13 * t33;
    r[9] = m21 * t13 + m22 * t23 + m23 * t33;
    r[10] = m31 * t13 + m32 * t23 + m33 * t33;
    r[11] = m41 * t13 + m42 * t23 + m43 * t33;
    r[12] = m14,
    r[13] = m24;
    r[14] = m34;
    r[15] = m44;

    return r;
});

function _MJS_m4x4makeScale3Local(x, y, z) {
    var r = new Float64Array(16);

    r[0] = x;
    r[1] = 0;
    r[2] = 0;
    r[3] = 0;
    r[4] = 0;
    r[5] = y;
    r[6] = 0;
    r[7] = 0;
    r[8] = 0;
    r[9] = 0;
    r[10] = z;
    r[11] = 0;
    r[12] = 0;
    r[13] = 0;
    r[14] = 0;
    r[15] = 1;

    return r;
}
var _MJS_m4x4makeScale3 = F3(_MJS_m4x4makeScale3Local);

var _MJS_m4x4makeScale = function(v) {
    return _MJS_m4x4makeScale3Local(v[0], v[1], v[2]);
};

var _MJS_m4x4scale3 = F4(function(x, y, z, m) {
    var r = new Float64Array(16);

    r[0] = m[0] * x;
    r[1] = m[1] * x;
    r[2] = m[2] * x;
    r[3] = m[3] * x;
    r[4] = m[4] * y;
    r[5] = m[5] * y;
    r[6] = m[6] * y;
    r[7] = m[7] * y;
    r[8] = m[8] * z;
    r[9] = m[9] * z;
    r[10] = m[10] * z;
    r[11] = m[11] * z;
    r[12] = m[12];
    r[13] = m[13];
    r[14] = m[14];
    r[15] = m[15];

    return r;
});

var _MJS_m4x4scale = F2(function(v, m) {
    var r = new Float64Array(16);
    var x = v[0];
    var y = v[1];
    var z = v[2];

    r[0] = m[0] * x;
    r[1] = m[1] * x;
    r[2] = m[2] * x;
    r[3] = m[3] * x;
    r[4] = m[4] * y;
    r[5] = m[5] * y;
    r[6] = m[6] * y;
    r[7] = m[7] * y;
    r[8] = m[8] * z;
    r[9] = m[9] * z;
    r[10] = m[10] * z;
    r[11] = m[11] * z;
    r[12] = m[12];
    r[13] = m[13];
    r[14] = m[14];
    r[15] = m[15];

    return r;
});

function _MJS_m4x4makeTranslate3Local(x, y, z) {
    var r = new Float64Array(16);

    r[0] = 1;
    r[1] = 0;
    r[2] = 0;
    r[3] = 0;
    r[4] = 0;
    r[5] = 1;
    r[6] = 0;
    r[7] = 0;
    r[8] = 0;
    r[9] = 0;
    r[10] = 1;
    r[11] = 0;
    r[12] = x;
    r[13] = y;
    r[14] = z;
    r[15] = 1;

    return r;
}
var _MJS_m4x4makeTranslate3 = F3(_MJS_m4x4makeTranslate3Local);

var _MJS_m4x4makeTranslate = function(v) {
    return _MJS_m4x4makeTranslate3Local(v[0], v[1], v[2]);
};

var _MJS_m4x4translate3 = F4(function(x, y, z, m) {
    var r = new Float64Array(16);
    var m11 = m[0];
    var m21 = m[1];
    var m31 = m[2];
    var m41 = m[3];
    var m12 = m[4];
    var m22 = m[5];
    var m32 = m[6];
    var m42 = m[7];
    var m13 = m[8];
    var m23 = m[9];
    var m33 = m[10];
    var m43 = m[11];

    r[0] = m11;
    r[1] = m21;
    r[2] = m31;
    r[3] = m41;
    r[4] = m12;
    r[5] = m22;
    r[6] = m32;
    r[7] = m42;
    r[8] = m13;
    r[9] = m23;
    r[10] = m33;
    r[11] = m43;
    r[12] = m11 * x + m12 * y + m13 * z + m[12];
    r[13] = m21 * x + m22 * y + m23 * z + m[13];
    r[14] = m31 * x + m32 * y + m33 * z + m[14];
    r[15] = m41 * x + m42 * y + m43 * z + m[15];

    return r;
});

var _MJS_m4x4translate = F2(function(v, m) {
    var r = new Float64Array(16);
    var x = v[0];
    var y = v[1];
    var z = v[2];
    var m11 = m[0];
    var m21 = m[1];
    var m31 = m[2];
    var m41 = m[3];
    var m12 = m[4];
    var m22 = m[5];
    var m32 = m[6];
    var m42 = m[7];
    var m13 = m[8];
    var m23 = m[9];
    var m33 = m[10];
    var m43 = m[11];

    r[0] = m11;
    r[1] = m21;
    r[2] = m31;
    r[3] = m41;
    r[4] = m12;
    r[5] = m22;
    r[6] = m32;
    r[7] = m42;
    r[8] = m13;
    r[9] = m23;
    r[10] = m33;
    r[11] = m43;
    r[12] = m11 * x + m12 * y + m13 * z + m[12];
    r[13] = m21 * x + m22 * y + m23 * z + m[13];
    r[14] = m31 * x + m32 * y + m33 * z + m[14];
    r[15] = m41 * x + m42 * y + m43 * z + m[15];

    return r;
});

var _MJS_m4x4makeLookAt = F3(function(eye, center, up) {
    var z = _MJS_v3directionLocal(eye, center, _MJS_v3temp1Local);
    var x = _MJS_v3normalizeLocal(_MJS_v3crossLocal(up, z, _MJS_v3temp2Local), _MJS_v3temp2Local);
    var y = _MJS_v3normalizeLocal(_MJS_v3crossLocal(z, x, _MJS_v3temp3Local), _MJS_v3temp3Local);
    var tm1 = _MJS_m4x4temp1Local;
    var tm2 = _MJS_m4x4temp2Local;

    tm1[0] = x[0];
    tm1[1] = y[0];
    tm1[2] = z[0];
    tm1[3] = 0;
    tm1[4] = x[1];
    tm1[5] = y[1];
    tm1[6] = z[1];
    tm1[7] = 0;
    tm1[8] = x[2];
    tm1[9] = y[2];
    tm1[10] = z[2];
    tm1[11] = 0;
    tm1[12] = 0;
    tm1[13] = 0;
    tm1[14] = 0;
    tm1[15] = 1;

    tm2[0] = 1; tm2[1] = 0; tm2[2] = 0; tm2[3] = 0;
    tm2[4] = 0; tm2[5] = 1; tm2[6] = 0; tm2[7] = 0;
    tm2[8] = 0; tm2[9] = 0; tm2[10] = 1; tm2[11] = 0;
    tm2[12] = -eye[0]; tm2[13] = -eye[1]; tm2[14] = -eye[2]; tm2[15] = 1;

    return _MJS_m4x4mulLocal(tm1, tm2);
});


function _MJS_m4x4transposeLocal(m) {
    var r = new Float64Array(16);

    r[0] = m[0]; r[1] = m[4]; r[2] = m[8]; r[3] = m[12];
    r[4] = m[1]; r[5] = m[5]; r[6] = m[9]; r[7] = m[13];
    r[8] = m[2]; r[9] = m[6]; r[10] = m[10]; r[11] = m[14];
    r[12] = m[3]; r[13] = m[7]; r[14] = m[11]; r[15] = m[15];

    return r;
}
var _MJS_m4x4transpose = _MJS_m4x4transposeLocal;

var _MJS_m4x4makeBasis = F3(function(vx, vy, vz) {
    var r = new Float64Array(16);

    r[0] = vx[0];
    r[1] = vx[1];
    r[2] = vx[2];
    r[3] = 0;
    r[4] = vy[0];
    r[5] = vy[1];
    r[6] = vy[2];
    r[7] = 0;
    r[8] = vz[0];
    r[9] = vz[1];
    r[10] = vz[2];
    r[11] = 0;
    r[12] = 0;
    r[13] = 0;
    r[14] = 0;
    r[15] = 1;

    return r;
});

// Kernel export aliases
var $Elm$Kernel$MJS$m4x4fromRecord = _MJS_m4x4fromRecord;
var $Elm$Kernel$MJS$m4x4identity = _MJS_m4x4identity;
var $Elm$Kernel$MJS$m4x4inverse = _MJS_m4x4inverse;
var $Elm$Kernel$MJS$m4x4inverseOrthonormal = _MJS_m4x4inverseOrthonormal;
var $Elm$Kernel$MJS$m4x4makeBasis = _MJS_m4x4makeBasis;
var $Elm$Kernel$MJS$m4x4makeFrustum = _MJS_m4x4makeFrustum;
var $Elm$Kernel$MJS$m4x4makeFrustumLocal = _MJS_m4x4makeFrustumLocal;
var $Elm$Kernel$MJS$m4x4makeLookAt = _MJS_m4x4makeLookAt;
var $Elm$Kernel$MJS$m4x4makeOrtho = _MJS_m4x4makeOrtho;
var $Elm$Kernel$MJS$m4x4makeOrtho2D = _MJS_m4x4makeOrtho2D;
var $Elm$Kernel$MJS$m4x4makeOrthoLocal = _MJS_m4x4makeOrthoLocal;
var $Elm$Kernel$MJS$m4x4makePerspective = _MJS_m4x4makePerspective;
var $Elm$Kernel$MJS$m4x4makeRotate = _MJS_m4x4makeRotate;
var $Elm$Kernel$MJS$m4x4makeScale = _MJS_m4x4makeScale;
var $Elm$Kernel$MJS$m4x4makeScale3 = _MJS_m4x4makeScale3;
var $Elm$Kernel$MJS$m4x4makeScale3Local = _MJS_m4x4makeScale3Local;
var $Elm$Kernel$MJS$m4x4makeTranslate = _MJS_m4x4makeTranslate;
var $Elm$Kernel$MJS$m4x4makeTranslate3 = _MJS_m4x4makeTranslate3;
var $Elm$Kernel$MJS$m4x4makeTranslate3Local = _MJS_m4x4makeTranslate3Local;
var $Elm$Kernel$MJS$m4x4mul = _MJS_m4x4mul;
var $Elm$Kernel$MJS$m4x4mulAffine = _MJS_m4x4mulAffine;
var $Elm$Kernel$MJS$m4x4mulLocal = _MJS_m4x4mulLocal;
var $Elm$Kernel$MJS$m4x4rotate = _MJS_m4x4rotate;
var $Elm$Kernel$MJS$m4x4scale = _MJS_m4x4scale;
var $Elm$Kernel$MJS$m4x4scale3 = _MJS_m4x4scale3;
var $Elm$Kernel$MJS$m4x4temp1Local = _MJS_m4x4temp1Local;
var $Elm$Kernel$MJS$m4x4temp2Local = _MJS_m4x4temp2Local;
var $Elm$Kernel$MJS$m4x4toRecord = _MJS_m4x4toRecord;
var $Elm$Kernel$MJS$m4x4translate = _MJS_m4x4translate;
var $Elm$Kernel$MJS$m4x4translate3 = _MJS_m4x4translate3;
var $Elm$Kernel$MJS$m4x4transpose = _MJS_m4x4transpose;
var $Elm$Kernel$MJS$m4x4transposeLocal = _MJS_m4x4transposeLocal;
var $Elm$Kernel$MJS$v2 = _MJS_v2;
var $Elm$Kernel$MJS$v2add = _MJS_v2add;
var $Elm$Kernel$MJS$v2direction = _MJS_v2direction;
var $Elm$Kernel$MJS$v2distance = _MJS_v2distance;
var $Elm$Kernel$MJS$v2distanceSquared = _MJS_v2distanceSquared;
var $Elm$Kernel$MJS$v2dot = _MJS_v2dot;
var $Elm$Kernel$MJS$v2fromRecord = _MJS_v2fromRecord;
var $Elm$Kernel$MJS$v2getX = _MJS_v2getX;
var $Elm$Kernel$MJS$v2getY = _MJS_v2getY;
var $Elm$Kernel$MJS$v2length = _MJS_v2length;
var $Elm$Kernel$MJS$v2lengthLocal = _MJS_v2lengthLocal;
var $Elm$Kernel$MJS$v2lengthSquared = _MJS_v2lengthSquared;
var $Elm$Kernel$MJS$v2negate = _MJS_v2negate;
var $Elm$Kernel$MJS$v2normalize = _MJS_v2normalize;
var $Elm$Kernel$MJS$v2scale = _MJS_v2scale;
var $Elm$Kernel$MJS$v2setX = _MJS_v2setX;
var $Elm$Kernel$MJS$v2setY = _MJS_v2setY;
var $Elm$Kernel$MJS$v2sub = _MJS_v2sub;
var $Elm$Kernel$MJS$v2toRecord = _MJS_v2toRecord;
var $Elm$Kernel$MJS$v3 = _MJS_v3;
var $Elm$Kernel$MJS$v3add = _MJS_v3add;
var $Elm$Kernel$MJS$v3cross = _MJS_v3cross;
var $Elm$Kernel$MJS$v3crossLocal = _MJS_v3crossLocal;
var $Elm$Kernel$MJS$v3direction = _MJS_v3direction;
var $Elm$Kernel$MJS$v3directionLocal = _MJS_v3directionLocal;
var $Elm$Kernel$MJS$v3distance = _MJS_v3distance;
var $Elm$Kernel$MJS$v3distanceSquared = _MJS_v3distanceSquared;
var $Elm$Kernel$MJS$v3dot = _MJS_v3dot;
var $Elm$Kernel$MJS$v3dotLocal = _MJS_v3dotLocal;
var $Elm$Kernel$MJS$v3fromRecord = _MJS_v3fromRecord;
var $Elm$Kernel$MJS$v3getX = _MJS_v3getX;
var $Elm$Kernel$MJS$v3getY = _MJS_v3getY;
var $Elm$Kernel$MJS$v3getZ = _MJS_v3getZ;
var $Elm$Kernel$MJS$v3length = _MJS_v3length;
var $Elm$Kernel$MJS$v3lengthLocal = _MJS_v3lengthLocal;
var $Elm$Kernel$MJS$v3lengthSquared = _MJS_v3lengthSquared;
var $Elm$Kernel$MJS$v3mul4x4 = _MJS_v3mul4x4;
var $Elm$Kernel$MJS$v3negate = _MJS_v3negate;
var $Elm$Kernel$MJS$v3normalize = _MJS_v3normalize;
var $Elm$Kernel$MJS$v3normalizeLocal = _MJS_v3normalizeLocal;
var $Elm$Kernel$MJS$v3scale = _MJS_v3scale;
var $Elm$Kernel$MJS$v3setX = _MJS_v3setX;
var $Elm$Kernel$MJS$v3setY = _MJS_v3setY;
var $Elm$Kernel$MJS$v3setZ = _MJS_v3setZ;
var $Elm$Kernel$MJS$v3sub = _MJS_v3sub;
var $Elm$Kernel$MJS$v3subLocal = _MJS_v3subLocal;
var $Elm$Kernel$MJS$v3temp1Local = _MJS_v3temp1Local;
var $Elm$Kernel$MJS$v3temp2Local = _MJS_v3temp2Local;
var $Elm$Kernel$MJS$v3temp3Local = _MJS_v3temp3Local;
var $Elm$Kernel$MJS$v3toRecord = _MJS_v3toRecord;
var $Elm$Kernel$MJS$v4 = _MJS_v4;
var $Elm$Kernel$MJS$v4add = _MJS_v4add;
var $Elm$Kernel$MJS$v4direction = _MJS_v4direction;
var $Elm$Kernel$MJS$v4distance = _MJS_v4distance;
var $Elm$Kernel$MJS$v4distanceSquared = _MJS_v4distanceSquared;
var $Elm$Kernel$MJS$v4dot = _MJS_v4dot;
var $Elm$Kernel$MJS$v4fromRecord = _MJS_v4fromRecord;
var $Elm$Kernel$MJS$v4getW = _MJS_v4getW;
var $Elm$Kernel$MJS$v4getX = _MJS_v4getX;
var $Elm$Kernel$MJS$v4getY = _MJS_v4getY;
var $Elm$Kernel$MJS$v4getZ = _MJS_v4getZ;
var $Elm$Kernel$MJS$v4length = _MJS_v4length;
var $Elm$Kernel$MJS$v4lengthLocal = _MJS_v4lengthLocal;
var $Elm$Kernel$MJS$v4lengthSquared = _MJS_v4lengthSquared;
var $Elm$Kernel$MJS$v4negate = _MJS_v4negate;
var $Elm$Kernel$MJS$v4normalize = _MJS_v4normalize;
var $Elm$Kernel$MJS$v4scale = _MJS_v4scale;
var $Elm$Kernel$MJS$v4setW = _MJS_v4setW;
var $Elm$Kernel$MJS$v4setX = _MJS_v4setX;
var $Elm$Kernel$MJS$v4setY = _MJS_v4setY;
var $Elm$Kernel$MJS$v4setZ = _MJS_v4setZ;
var $Elm$Kernel$MJS$v4sub = _MJS_v4sub;
var $Elm$Kernel$MJS$v4toRecord = _MJS_v4toRecord;

// VIRTUAL DOM

function _VDom_text(text) { return { $: 'VText', text: text }; }
// elm/virtual-dom's `_VirtualDom_organizeFacts` merges repeated `className`
// (and `class`) declarations into a single space-joined value (see
// `_VirtualDom_addClass`). alm keeps facts as an attribute list, so mirror that
// merge here — otherwise `Html.div [ class "a", class "b" ]` would not be
// structurally equal to a node built with a single `class "a b"`.
function _VDom_organize(attrs) {
    var classNames = 0;
    var classes = 0;
    for (var i = 0; i < attrs.length; i++) {
        var a = attrs[i];
        if (a.$ === 'AProp' && a.key === 'className') { classNames++; }
        else if (a.$ === 'AAttr' && a.key === 'class' && !a.ns) { classes++; }
    }
    if (classNames < 2 && classes < 2) { return attrs; }
    var out = [];
    var cnIdx = -1;
    var cIdx = -1;
    for (var j = 0; j < attrs.length; j++) {
        var b = attrs[j];
        if (b.$ === 'AProp' && b.key === 'className') {
            if (cnIdx === -1) { cnIdx = out.length; out.push(b); }
            else { var p = out[cnIdx]; out[cnIdx] = { $: 'AProp', key: 'className', val: p.val ? p.val + ' ' + b.val : b.val }; }
        } else if (b.$ === 'AAttr' && b.key === 'class' && !b.ns) {
            if (cIdx === -1) { cIdx = out.length; out.push(b); }
            else { var q = out[cIdx]; out[cIdx] = { $: 'AAttr', key: 'class', val: q.val ? q.val + ' ' + b.val : b.val }; }
        } else { out.push(b); }
    }
    return out;
}
// XSS ATTACK VECTOR CHECKS — elm/virtual-dom screens every tag, attribute key
// and URI that a program can build dynamically. The regexes look freaky
// because tabs may appear inside a href protocol and it still works, so
// '\tjava\tSCRIPT:alert(1)' and 'javascript:alert(1)' are the same in practice.
var _VDom_RE_script = /^script$/i;
var _VDom_RE_on_formAction = /^(on|formAction$)/i;
var _VDom_RE_js = /^\s*j\s*a\s*v\s*a\s*s\s*c\s*r\s*i\s*p\s*t\s*:/i;
var _VDom_RE_js_html = /^\s*(j\s*a\s*v\s*a\s*s\s*c\s*r\s*i\s*p\s*t\s*:|d\s*a\s*t\s*a\s*:\s*t\s*e\s*x\s*t\s*\/\s*h\s*t\s*m\s*l\s*(,|;))/i;
var _VDom_XSS = 'javascript:alert("This is an XSS vector. Please use ports or web components instead.")';
function _VDom_noScript(tag) { return _VDom_RE_script.test(tag) ? 'p' : tag; }
function _VDom_noOnOrFormAction(key) { return _VDom_RE_on_formAction.test(key) ? 'data-' + key : key; }
function _VDom_noInnerHtmlOrFormAction(key) { return key == 'innerHTML' || key == 'formAction' ? 'data-' + key : key; }
function _VDom_noJavaScriptUri(value) { return _VDom_RE_js.test(value) ? _VDom_XSS : value; }
function _VDom_noJavaScriptOrHtmlUri(value) { return _VDom_RE_js_html.test(value) ? _VDom_XSS : value; }
function _VDom_noJavaScriptOrHtmlJson(value) {
    return typeof value === 'string' && _VDom_RE_js_html.test(value) ? _VDom_XSS : value;
}

function _VDom_node(tag) {
    return F2(function (attrs, kids) {
        return { $: 'VNode', tag: tag, attrs: _VDom_organize(_List_toArray(attrs)), kids: _List_toArray(kids) };
    });
}
function _VDom_nodeNS(tag) {
    return F2(function (attrs, kids) {
        return {
            $: 'VNode', tag: tag, ns: 'http://www.w3.org/2000/svg',
            attrs: _VDom_organize(_List_toArray(attrs)), kids: _List_toArray(kids)
        };
    });
}

var $Html$text = _VDom_text;
var $VirtualDom$text = _VDom_text;
var $VirtualDom$node = function (tag) { return _VDom_node(_VDom_noScript(tag)); };
var $VirtualDom$nodeNS = F2(function (ns, tag) {
    tag = _VDom_noScript(tag);
    return F2(function (attrs, kids) {
        return { $: 'VNode', tag: tag, ns: ns, attrs: _VDom_organize(_List_toArray(attrs)), kids: _List_toArray(kids) };
    });
});
var $VirtualDom$attribute = F2(function (key, val) {
    return { $: 'AAttr', key: _VDom_noOnOrFormAction(key), val: _VDom_noJavaScriptOrHtmlUri(val) };
});
var $VirtualDom$property = F2(function (key, val) {
    return { $: 'AProp', key: _VDom_noInnerHtmlOrFormAction(key), val: _VDom_noJavaScriptOrHtmlJson(val) };
});
var $VirtualDom$style = F2(function (key, val) { return { $: 'AStyle', key: key, val: val }; });
// A managed widget node (elm's Elm.Kernel.VirtualDom.custom). `render(model)`
// produces the DOM element; `diff(oldModel, newModel)` returns a `(dom) => dom`
// patcher applied on re-render. `factList` are ordinary attributes.
var _VirtualDom_doc = typeof document !== 'undefined' ? document : undefined;
function _VirtualDom_custom(factList, model, render, diff) {
    return { $: 'VCustom', attrs: _VDom_organize(_List_toArray(factList)), model: model, render: render, diff: diff };
}

var $VirtualDom$map = F2(function (f, vnode) { return { $: 'VMap', f: f, node: vnode }; });
var $Html$node = $VirtualDom$node;
var $Html$map = F2(function (f, vnode) { return { $: 'VMap', f: f, node: vnode }; });
var $Svg$map = $Html$map;
var $Svg$text = _VDom_text;
var $Svg$node = function (tag) { return _VDom_nodeNS(_VDom_noScript(tag)); };

var $Html$Keyed$node = function (tag) {
    tag = _VDom_noScript(tag);
    return F2(function (attrs, keyedKids) {
        return {
            $: 'VKeyed', tag: tag, attrs: _VDom_organize(_List_toArray(attrs)),
            kids: _List_toArray(keyedKids) // (key, node) tuples
        };
    });
};
var $Html$Keyed$ul = $Html$Keyed$node('ul');
var $Html$Keyed$ol = $Html$Keyed$node('ol');
var $VirtualDom$keyedNode = $Html$Keyed$node;
var $VirtualDom$keyedNodeNS = F2(function (ns, tag) {
    tag = _VDom_noScript(tag);
    return F2(function (attrs, keyedKids) {
        return {
            $: 'VKeyed', tag: tag, ns: ns, attrs: _VDom_organize(_List_toArray(attrs)),
            kids: _List_toArray(keyedKids)
        };
    });
});
var $VirtualDom$attributeNS = F3(function (ns, key, val) {
    return { $: 'AAttr', key: _VDom_noOnOrFormAction(key), val: _VDom_noJavaScriptOrHtmlUri(val), ns: ns };
});
var $VirtualDom$on = F2(function (name, handler) {
    switch (handler.$) {
        case 'MayStopPropagation': return _VDom_on(name, handler.a, { pair: true, stopField: true });
        case 'MayPreventDefault': return _VDom_on(name, handler.a, { pair: true, preventField: true });
        case 'Custom': return _VDom_on(name, handler.a, { custom: true });
        default: return _VDom_on(name, handler.a);
    }
});

var $Html$Lazy$lazy = F2(function (f, a) { return { $: 'VLazy', f: f, args: [a] }; });
var $Html$Lazy$lazy2 = F3(function (f, a, b) { return { $: 'VLazy', f: f, args: [a, b] }; });
var $Html$Lazy$lazy3 = F4(function (f, a, b, c) { return { $: 'VLazy', f: f, args: [a, b, c] }; });
var $Html$Lazy$lazy4 = F5(function (f, a, b, c, d) { return { $: 'VLazy', f: f, args: [a, b, c, d] }; });
var $Html$Lazy$lazy5 = _Fn(6, function (f, a, b, c, d, e) { return { $: 'VLazy', f: f, args: [a, b, c, d, e] }; });
var $Html$Lazy$lazy6 = _Fn(7, function (f, a, b, c, d, e, g) { return { $: 'VLazy', f: f, args: [a, b, c, d, e, g] }; });
var $Html$Lazy$lazy7 = _Fn(8, function (f, a, b, c, d, e, g, h) { return { $: 'VLazy', f: f, args: [a, b, c, d, e, g, h] }; });
var $Html$Lazy$lazy8 = _Fn(9, function (f, a, b, c, d, e, g, h, i) { return { $: 'VLazy', f: f, args: [a, b, c, d, e, g, h, i] }; });
var $VirtualDom$lazy = $Html$Lazy$lazy;
var $VirtualDom$lazy2 = $Html$Lazy$lazy2;
var $VirtualDom$lazy3 = $Html$Lazy$lazy3;
var $VirtualDom$lazy4 = $Html$Lazy$lazy4;
var $VirtualDom$lazy5 = $Html$Lazy$lazy5;
var $VirtualDom$lazy6 = $Html$Lazy$lazy6;
var $VirtualDom$lazy7 = $Html$Lazy$lazy7;
var $VirtualDom$lazy8 = $Html$Lazy$lazy8;

function _VDom_forceLazy(vnode) {
    if (!vnode.forced) {
        var result = vnode.f;
        for (var i = 0; i < vnode.args.length; i++) { result = result(vnode.args[i]); }
        vnode.forced = result;
    }
    return vnode.forced;
}

function _VDom_sameLazy(a, b) {
    if (a.f !== b.f || a.args.length !== b.args.length) { return false; }
    for (var i = 0; i < a.args.length; i++) {
        if (a.args[i] !== b.args[i]) { return false; }
    }
    return true;
}

// Attributes are tagged with how they apply to a DOM node.
var $Html$Attributes$style = F2(function (key, val) { return { $: 'AStyle', key: key, val: val }; });
var $Html$Attributes$attribute = $VirtualDom$attribute;
var $Html$Attributes$map = F2(function (f, attr) {
    return attr.$ === 'AEvent' ? { $: 'AEvent', name: attr.name, toMsg: function (e) { return f(attr.toMsg(e)); }, opts: attr.opts } : attr;
});
var $VirtualDom$mapAttribute = $Html$Attributes$map;
function _VDom_prop(key) {
    return function (val) { return { $: 'AProp', key: key, val: val }; };
}
// Events carry a Json decoder run against the DOM event, like real Elm.
// The decoder yields the message; `stop`/`prevent` control propagation.
function _VDom_on(name, decoder, opts) {
    return { $: 'AEvent', name: name, decoder: decoder, opts: opts };
}

function _Json_succeedDecoder(msg) {
    // `succeed`/`value` let structural equality compare two `succeed` decoders
    // by their produced value (elm represents decoders as data, so `==` works;
    // alm uses closures, so record the value for comparison — see _Utils_eqHelp).
    return { $: 'Decoder', run: function (_v) { return { ok: true, value: msg }; }, succeed: true, value: msg };
}

var $Html$Events$on = F2(function (name, decoder) { return _VDom_on(name, decoder); });
var $Html$Events$stopPropagationOn = F2(function (name, decoder) {
    return _VDom_on(name, decoder, { pair: true, stopField: true });
});
var $Html$Events$preventDefaultOn = F2(function (name, decoder) {
    return _VDom_on(name, decoder, { pair: true, preventField: true });
});
var $Html$Events$onClick = function (msg) { return _VDom_on('click', _Json_succeedDecoder(msg)); };
var $Html$Events$onDoubleClick = function (msg) { return _VDom_on('dblclick', _Json_succeedDecoder(msg)); };
var $Html$Events$onMouseDown = function (msg) { return _VDom_on('mousedown', _Json_succeedDecoder(msg)); };
var $Html$Events$onMouseUp = function (msg) { return _VDom_on('mouseup', _Json_succeedDecoder(msg)); };
var $Html$Events$onMouseEnter = function (msg) { return _VDom_on('mouseenter', _Json_succeedDecoder(msg)); };
var $Html$Events$onMouseLeave = function (msg) { return _VDom_on('mouseleave', _Json_succeedDecoder(msg)); };
var $Html$Events$onMouseOver = function (msg) { return _VDom_on('mouseover', _Json_succeedDecoder(msg)); };
var $Html$Events$onMouseOut = function (msg) { return _VDom_on('mouseout', _Json_succeedDecoder(msg)); };
var $Html$Events$custom = F2(function (name, decoder) {
    return _VDom_on(name, decoder, { custom: true });
});
var $Html$Events$targetValue = _Json_decoder(function (e) {
    return e && e.target && typeof e.target.value === 'string'
        ? _Json_ok(e.target.value)
        : _Json_expecting('an event with target.value', e);
});
var $Html$Events$targetChecked = _Json_decoder(function (e) {
    return e && e.target && typeof e.target.checked === 'boolean'
        ? _Json_ok(e.target.checked)
        : _Json_expecting('an event with target.checked', e);
});
var $Html$Events$keyCode = _Json_decoder(function (e) {
    return e && typeof e.keyCode === 'number'
        ? _Json_ok(e.keyCode)
        : _Json_expecting('an event with keyCode', e);
});
var $Html$Events$onBlur = function (msg) { return _VDom_on('blur', _Json_succeedDecoder(msg)); };
var $Html$Events$onFocus = function (msg) { return _VDom_on('focus', _Json_succeedDecoder(msg)); };
var $Html$Events$onInput = function (toMsg) {
    return _VDom_on('input', {
        $: 'Decoder',
        run: function (e) { return { ok: true, value: toMsg(e.target.value) }; }
    });
};
var $Html$Events$onCheck = function (toMsg) {
    return _VDom_on('change', {
        $: 'Decoder',
        run: function (e) { return { ok: true, value: toMsg(e.target.checked) }; }
    });
};
var $Html$Events$onSubmit = function (msg) {
    return _VDom_on('submit', _Json_succeedDecoder(msg), { preventDefault: true });
};

// RENDER — build a real DOM node from a virtual node.

function _VDom_render(vnode, dispatch, doc) {
    switch (vnode.$) {
        case 'VText':
            return doc.createTextNode(vnode.text);
        case 'VMap': {
            var f = vnode.f;
            return _VDom_render(vnode.node, function (msg) { dispatch(f(msg)); }, doc);
        }
        case 'VLazy':
            return _VDom_render(_VDom_forceLazy(vnode), dispatch, doc);
        case 'VCustom': {
            // A managed widget (e.g. WebGL): `render(model)` builds the DOM
            // element; `attrs` are ordinary facts applied on top.
            var cdom = vnode.render(vnode.model);
            cdom._almListeners = {};
            for (var ci = 0; ci < vnode.attrs.length; ci++) {
                _VDom_applyAttr(cdom, vnode.attrs[ci], dispatch);
            }
            return cdom;
        }
        default: {
            var dom = vnode.ns && doc.createElementNS
                ? doc.createElementNS(vnode.ns, vnode.tag)
                : doc.createElement(vnode.tag);
            dom._almListeners = {};
            for (var i = 0; i < vnode.attrs.length; i++) {
                _VDom_applyAttr(dom, vnode.attrs[i], dispatch);
            }
            for (var k = 0; k < vnode.kids.length; k++) {
                var kid = vnode.$ === 'VKeyed' ? vnode.kids[k].b : vnode.kids[k];
                dom.appendChild(_VDom_render(kid, dispatch, doc));
            }
            return dom;
        }
    }
}

function _VDom_applyAttr(dom, attr, dispatch) {
    switch (attr.$) {
        case 'AStyle':
            dom.style[attr.key] = attr.val;
            return;
        case 'AAttr':
            if (attr.ns && dom.setAttributeNS) { dom.setAttributeNS(attr.ns, attr.key, attr.val); }
            else { dom.setAttribute(attr.key, attr.val); }
            return;
        case 'AProp':
            // `value` and `checked` are compared with what the element shows:
            // see `_VDom_attrChanged`.
            if ((attr.key !== 'value' && attr.key !== 'checked') || dom[attr.key] !== attr.val) { dom[attr.key] = attr.val; }
            return;
        case 'AEvent': {
            var record = dom._almListeners[attr.name];
            if (!record) {
                record = dom._almListeners[attr.name] = {
                    handler: function (e) {
                        var opts = record.opts || {};
                        if (opts.preventDefault && e.preventDefault) { e.preventDefault(); }
                        var result = record.decoder.run(e);
                        if (!result.ok) { return; }
                        var msg = result.value;
                        if (opts.custom) {
                            if (msg.stopPropagation && e.stopPropagation) { e.stopPropagation(); }
                            if (msg.preventDefault && e.preventDefault) { e.preventDefault(); }
                            msg = msg.message;
                        } else if (opts.pair) {
                            // Decoder produced ( msg, Bool ).
                            var doIt = msg.b;
                            msg = msg.a;
                            if (doIt && opts.stopField && e.stopPropagation) { e.stopPropagation(); }
                            if (doIt && opts.preventField && e.preventDefault) { e.preventDefault(); }
                        }
                        record.dispatch(msg);
                    }
                };
                dom.addEventListener(attr.name, record.handler);
            }
            record.decoder = attr.decoder;
            record.opts = attr.opts;
            record.dispatch = dispatch;
            return;
        }
    }
}

function _VDom_attrKey(attr) {
    return attr.$ + ':' + (attr.key || attr.name);
}

// Whether the new attr differs from the old one with the same key, so patch can
// skip re-applying an unchanged attribute (avoids thousands of redundant
// className/setAttribute writes when a keyed list re-renders and only a couple
// of rows actually changed). Events always "change": re-applying refreshes the
// handler's decoder + dispatch (cheap — the listener is only attached once), and
// their decoder closures aren't value-comparable.
function _VDom_attrChanged(prev, attr) {
    switch (attr.$) {
        case 'AStyle': return prev.val !== attr.val;
        case 'AAttr':  return prev.val !== attr.val || prev.ns !== attr.ns;
        // `value` and `checked` are what the user changes on the page, so the
        // last description says nothing of what the element shows: they are
        // always applied (typing a letter the program does not let in must
        // take it out again), and `_VDom_applyAttr` sets what differs.
        case 'AProp':  return prev.val !== attr.val || attr.key === 'value' || attr.key === 'checked';
        default:       return true; // AEvent
    }
}

function _VDom_unapplyAttr(dom, attr) {
    switch (attr.$) {
        case 'AStyle':
            dom.style[attr.key] = '';
            return;
        case 'AAttr':
            dom.removeAttribute(attr.key);
            return;
        case 'AProp':
            dom[attr.key] = typeof attr.val === 'boolean' ? false : '';
            return;
        case 'AEvent': {
            var record = dom._almListeners[attr.name];
            if (record) {
                dom.removeEventListener(attr.name, record.handler);
                delete dom._almListeners[attr.name];
            }
            return;
        }
    }
}

// PATCH — diff by position, mutating the existing DOM where possible.

function _VDom_patch(dom, oldV, newV, dispatch, doc) {
    if (oldV === newV) { return dom; }

    if (oldV.$ === 'VLazy' && newV.$ === 'VLazy' && _VDom_sameLazy(oldV, newV)) {
        newV.forced = oldV.forced;
        return dom;
    }
    if (oldV.$ === 'VLazy' || newV.$ === 'VLazy') {
        var oldForced = oldV.$ === 'VLazy' ? _VDom_forceLazy(oldV) : oldV;
        var newForced = newV.$ === 'VLazy' ? _VDom_forceLazy(newV) : newV;
        return _VDom_patch(dom, oldForced, newForced, dispatch, doc);
    }

    if (oldV.$ === 'VMap' && newV.$ === 'VMap') {
        var f = newV.f;
        return _VDom_patch(dom, oldV.node, newV.node, function (msg) { dispatch(f(msg)); }, doc);
    }

    if (oldV.$ === 'VText' && newV.$ === 'VText') {
        if (oldV.text !== newV.text) { dom.textContent = newV.text; }
        return dom;
    }

    // A managed widget with the same `render`: let its `diff` redraw the DOM in
    // place, then reconcile the plain facts. A different render (or kind) falls
    // through to a full replace below.
    if (oldV.$ === 'VCustom' && newV.$ === 'VCustom' && oldV.render === newV.render) {
        var cdom = newV.diff(oldV.model, newV.model)(dom);
        var oldCA = {};
        for (var ca = 0; ca < oldV.attrs.length; ca++) { oldCA[_VDom_attrKey(oldV.attrs[ca])] = oldV.attrs[ca]; }
        var newCK = {};
        for (var cb = 0; cb < newV.attrs.length; cb++) {
            var cattr = newV.attrs[cb], cak = _VDom_attrKey(cattr);
            newCK[cak] = true;
            var cprev = oldCA[cak];
            if (cprev === undefined || _VDom_attrChanged(cprev, cattr)) { _VDom_applyAttr(cdom, cattr, dispatch); }
        }
        for (var cak2 in oldCA) { if (!newCK[cak2]) { _VDom_unapplyAttr(cdom, oldCA[cak2]); } }
        return cdom;
    }

    if (oldV.$ !== newV.$ || oldV.tag !== newV.tag || oldV.ns !== newV.ns) {
        var replacement = _VDom_render(newV, dispatch, doc);
        dom.parentNode.replaceChild(replacement, dom);
        return replacement;
    }

    // Same tag: diff attributes. Fast path — when the attr lists line up by key
    // (the common case: same view code, only values differ), diff positionally
    // with NO per-node map allocation. This is the hot path of a keyed re-render
    // (thousands of nodes), so avoiding the `{}` + inserts + `for..in` per node
    // matters. Fall back to a keyed diff only when attrs were added/removed/
    // reordered (lengths or per-position keys differ).
    var oldA = oldV.attrs, newA = newV.attrs, i, aligned = oldA.length === newA.length;
    if (aligned) {
        for (i = 0; i < newA.length; i++) {
            var oa = oldA[i], na = newA[i];
            if (oa.$ !== na.$ || (oa.key || oa.name) !== (na.key || na.name)) { aligned = false; break; }
        }
    }
    if (aligned) {
        for (i = 0; i < newA.length; i++) {
            if (_VDom_attrChanged(oldA[i], newA[i])) { _VDom_applyAttr(dom, newA[i], dispatch); }
        }
    } else {
        var oldAttrs = {};
        for (i = 0; i < oldA.length; i++) { oldAttrs[_VDom_attrKey(oldA[i])] = oldA[i]; }
        var newKeys = {};
        for (i = 0; i < newA.length; i++) {
            var attr = newA[i], ak = _VDom_attrKey(attr);
            newKeys[ak] = true;
            var prev = oldAttrs[ak];
            if (prev === undefined || _VDom_attrChanged(prev, attr)) { _VDom_applyAttr(dom, attr, dispatch); }
        }
        for (var key in oldAttrs) {
            if (!newKeys[key]) { _VDom_unapplyAttr(dom, oldAttrs[key]); }
        }
    }

    if (oldV.$ === 'VKeyed') {
        return _VDom_patchKeyed(dom, oldV, newV, dispatch, doc);
    }

    // ...then children by index.
    var oldKids = oldV.kids, newKids = newV.kids;
    var shared = Math.min(oldKids.length, newKids.length);
    for (var k = 0; k < shared; k++) {
        _VDom_patch(dom.childNodes[k], oldKids[k], newKids[k], dispatch, doc);
    }
    for (var d = oldKids.length; d > newKids.length; d--) {
        dom.removeChild(dom.childNodes[d - 1]);
    }
    for (var n = oldKids.length; n < newKids.length; n++) {
        dom.appendChild(_VDom_render(newKids[n], dispatch, doc));
    }
    return dom;
}

// Longest increasing subsequence over `source` (old positions of the new
// children; -1 marks a freshly rendered node). Returns a boolean mask marking
// the reused children whose relative order is already correct, so they can stay
// put while everything else is moved into place. Standard patience-sorting LIS.
function _VDom_keyedStable(source) {
    var n = source.length;
    var stay = new Array(n);
    for (var x = 0; x < n; x++) { stay[x] = false; }
    var parent = new Array(n);
    var tails = []; // indices into source; source[tails[k]] increasing
    for (var i = 0; i < n; i++) {
        if (source[i] === -1) { continue; } // new node: never stays
        if (tails.length === 0) { tails.push(i); parent[i] = -1; continue; }
        var last = tails[tails.length - 1];
        if (source[last] < source[i]) { parent[i] = last; tails.push(i); continue; }
        var lo = 0, hi = tails.length - 1;
        while (lo < hi) {
            var mid = (lo + hi) >> 1;
            if (source[tails[mid]] < source[i]) { lo = mid + 1; } else { hi = mid; }
        }
        parent[i] = lo > 0 ? tails[lo - 1] : -1;
        tails[lo] = i;
    }
    var u = tails.length;
    var v = u > 0 ? tails[u - 1] : -1;
    while (u-- > 0) { stay[v] = true; v = parent[v]; }
    return stay;
}

function _VDom_patchKeyed(dom, oldV, newV, dispatch, doc) {
    // Reuse DOM nodes for matching keys and move only the ones that actually
    // moved. `source[j]` is the old index of new child j (-1 if freshly
    // rendered); the LIS of `source` is the set of nodes already in the right
    // relative order, which we leave untouched.
    var oldKids = oldV.kids, newKids = newV.kids;
    var n = newKids.length;

    // Fast path: identical keys in identical order — nothing moved (select,
    // update-in-place, an edit that doesn't reorder). Diff positionally with
    // ZERO allocation, skipping the oldByKey map, the source/used scratch and
    // the LIS pass. Mirrors the wasm reconciler: for an unchanged lazy child
    // (999/1000 on select) the reference compare short-circuits BEFORE touching
    // the DOM, so only the rows that actually changed cost a childNodes fetch +
    // patch. A same-key positional patch replaces the node in place if its tag
    // changed, so `kids` stays index-aligned throughout.
    if (n === oldKids.length) {
        var aligned = true;
        for (var s = 0; s < n; s++) {
            if (oldKids[s].a !== newKids[s].a) { aligned = false; break; }
        }
        if (aligned) {
            var kids = dom.childNodes;
            for (var p = 0; p < n; p++) {
                var ov = oldKids[p].b, nv = newKids[p].b;
                if (ov === nv) { continue; }
                if (ov.$ === 'VLazy' && nv.$ === 'VLazy' && _VDom_sameLazy(ov, nv)) { nv.forced = ov.forced; continue; }
                _VDom_patch(kids[p], ov, nv, dispatch, doc);
            }
            return dom;
        }
    }

    var oldByKey = {};
    for (var i = 0; i < oldKids.length; i++) {
        oldByKey[oldKids[i].a] = { vnode: oldKids[i].b, dom: dom.childNodes[i], index: i };
    }

    var newDoms = new Array(n);
    var source = new Array(n);
    var used = {};
    for (var j = 0; j < n; j++) {
        var key = newKids[j].a;
        var newKid = newKids[j].b;
        var old = !used[key] && oldByKey[key];
        if (old) {
            used[key] = true;
            source[j] = old.index;
            newDoms[j] = _VDom_patch(old.dom, old.vnode, newKid, dispatch, doc);
        } else {
            source[j] = -1;
            newDoms[j] = _VDom_render(newKid, dispatch, doc);
        }
    }

    // Drop DOM nodes whose key disappeared.
    for (var k = 0; k < oldKids.length; k++) {
        if (!used[oldKids[k].a]) {
            var gone = oldByKey[oldKids[k].a].dom;
            if (gone && gone.parentNode === dom) { dom.removeChild(gone); }
        }
    }

    // Insert/move from the end so `next` is always an already-placed node.
    var stay = _VDom_keyedStable(source);
    var next = null;
    for (var m = n - 1; m >= 0; m--) {
        var node = newDoms[m];
        if (source[m] === -1 || !stay[m]) {
            dom.insertBefore(node, next);
        }
        next = node;
    }
    return dom;
}

// JSON — Elm.Kernel.Json. Decoders are objects with a `run` function from
// a JS value to { ok: true, value } or { ok: false, error }.

function _Json_ok(value) { return { ok: true, value: value }; }
function _Json_err(error) { return { ok: false, error: error }; }
function _Json_failure(msg, value) {
    return _Json_err({ $: 'Failure', a: msg, b: value });
}
function _Json_decoder(run) { return { $: 'Decoder', run: run }; }
function _Json_expecting(what, value) {
    return _Json_failure('Expecting ' + what, value);
}
function _Json_runDecoder(decoder, value) {
    var r = decoder.run(value);
    return r.ok ? $Result$Ok(r.value) : $Result$Err(r.error);
}

var $Json$Decode$string = _Json_decoder(function (v) {
    return typeof v === 'string' ? _Json_ok(v) : _Json_expecting('a STRING', v);
});
var $Json$Decode$int = _Json_decoder(function (v) {
    // Match elm: accept 32-bit ints via the fast (v|0) path, and any finite
    // whole number beyond int32 range via the second branch. `(v | 0) === v`
    // alone caps at 2^31, wrongly rejecting e.g. 2147483648.
    if (typeof v !== 'number') { return _Json_expecting('an INT', v); }
    if (-2147483647 < v && v < 2147483647 && (v | 0) === v) { return _Json_ok(v); }
    if (isFinite(v) && !(v % 1)) { return _Json_ok(v); }
    return _Json_expecting('an INT', v);
});
var $Json$Decode$float = _Json_decoder(function (v) {
    return typeof v === 'number' ? _Json_ok(v) : _Json_expecting('a FLOAT', v);
});
var $Json$Decode$bool = _Json_decoder(function (v) {
    return typeof v === 'boolean' ? _Json_ok(v) : _Json_expecting('a BOOL', v);
});
var $Json$Decode$value = _Json_decoder(_Json_ok);
var $Json$Decode$_null = function (fallback) {
    return _Json_decoder(function (v) {
        return v === null ? _Json_ok(fallback) : _Json_expecting('null', v);
    });
};
var $Json$Decode$succeed = function (x) {
    return { $: 'Decoder', run: function (_v) { return _Json_ok(x); }, succeed: true, value: x };
};
var $Json$Decode$fail = function (msg) {
    return _Json_decoder(function (v) { return _Json_failure(msg, v); });
};
var $Json$Decode$nullable = function (decoder) {
    // elm: oneOf [ null Nothing, map Just decoder ] — so the failure on a
    // non-null, non-matching value is a OneOf of both branches' errors.
    return $Json$Decode$oneOf(_List_fromArray([
        $Json$Decode$_null($Maybe$Nothing),
        A2($Json$Decode$map, $Maybe$Just, decoder)
    ]));
};
var $Json$Decode$maybe = function (decoder) {
    return _Json_decoder(function (v) {
        var r = decoder.run(v);
        return _Json_ok(r.ok ? $Maybe$Just(r.value) : $Maybe$Nothing);
    });
};
var $Json$Decode$list = function (decoder) {
    return _Json_decoder(function (v) {
        if (!Array.isArray(v)) { return _Json_expecting('a LIST', v); }
        var out = [];
        for (var i = 0; i < v.length; i++) {
            var r = decoder.run(v[i]);
            if (!r.ok) { return _Json_err({ $: 'Index', a: i, b: r.error }); }
            out.push(r.value);
        }
        return _Json_ok(_List_fromArray(out));
    });
};
var $Json$Decode$oneOrMore = F2(function (toValue, decoder) {
    return _Json_decoder(function (v) {
        var r = $Json$Decode$list(decoder).run(v);
        if (!r.ok) { return r; }
        var arr = _List_toArray(r.value);
        if (arr.length === 0) { return _Json_expecting('a JSON ARRAY with at least ONE element', v); }
        return _Json_ok(A2(toValue, arr[0], _List_fromArray(arr.slice(1))));
    });
});
var $Json$Decode$array = function (decoder) {
    return _Json_decoder(function (v) {
        if (!Array.isArray(v)) { return _Json_expecting('an ARRAY', v); }
        var r = $Json$Decode$list(decoder).run(v);
        return r.ok ? _Json_ok($Array$fromList(r.value)) : r;
    });
};
var $Json$Decode$keyValuePairs = function (decoder) {
    return _Json_decoder(function (v) {
        if (v === null || typeof v !== 'object' || Array.isArray(v)) {
            return _Json_expecting('an OBJECT', v);
        }
        var out = [];
        for (var key in v) {
            var r = decoder.run(v[key]);
            if (!r.ok) { return _Json_err({ $: 'Field', a: key, b: r.error }); }
            out.push({ $: '#2', a: key, b: r.value });
        }
        return _Json_ok(_List_fromArray(out));
    });
};
var $Json$Decode$dict = function (decoder) {
    return _Json_decoder(function (v) {
        var r = $Json$Decode$keyValuePairs(decoder).run(v);
        return r.ok ? _Json_ok($Dict$fromList(r.value)) : r;
    });
};
var $Json$Decode$field = F2(function (name, decoder) {
    return _Json_decoder(function (v) {
        if (v === null || typeof v !== 'object' || !(name in v)) {
            return _Json_expecting('an OBJECT with a field named `' + name + '`', v);
        }
        var r = decoder.run(v[name]);
        return r.ok ? r : _Json_err({ $: 'Field', a: name, b: r.error });
    });
});
var $Json$Decode$at = F2(function (path, decoder) {
    var names = _List_toArray(path);
    var result = decoder;
    for (var i = names.length; i--;) { result = A2($Json$Decode$field, names[i], result); }
    return result;
});
var $Json$Decode$index = F2(function (i, decoder) {
    return _Json_decoder(function (v) {
        if (!Array.isArray(v)) { return _Json_expecting('an ARRAY', v); }
        if (i >= v.length) {
            return _Json_expecting('a LONGER array. Need index ' + i + ' but only see ' + v.length + ' entries', v);
        }
        var r = decoder.run(v[i]);
        return r.ok ? r : _Json_err({ $: 'Index', a: i, b: r.error });
    });
});
var $Json$Decode$oneOf = function (decoders) {
    var arr = _List_toArray(decoders);
    return _Json_decoder(function (v) {
        var errors = [];
        for (var i = 0; i < arr.length; i++) {
            var r = arr[i].run(v);
            if (r.ok) { return r; }
            errors.push(r.error);
        }
        return _Json_err({ $: 'OneOf', a: _List_fromArray(errors) });
    });
};
var $Json$Decode$lazy = function (thunk) {
    return _Json_decoder(function (v) { return thunk(_Utils_Tuple0).run(v); });
};
var $Json$Decode$map = F2(function (f, d) {
    return _Json_decoder(function (v) {
        var r = d.run(v);
        return r.ok ? _Json_ok(f(r.value)) : r;
    });
});
function _Json_mapMany(f, decoders) {
    // The function is called once, with every value: handed them one at a
    // time it made a closure for each (and a record constructor a copy of
    // the values so far).
    var n = decoders.length;
    return _Json_decoder(function (v) {
        var values = new Array(n);
        for (var i = 0; i < n; i++) {
            var r = decoders[i].run(v);
            if (!r.ok) { return r; }
            values[i] = r.value;
        }
        return _Json_ok(_An(f, values));
    });
}
// The decoders of flags (`js_flags_decoder`): a record is its fields by name,
// a tuple an array by index.
function _Json_record(names, decoders) {
    var n = names.length, fields = new Array(n);
    for (var i = 0; i < n; i++) { fields[i] = A2($Json$Decode$field, names[i], decoders[i]); }
    return _Json_decoder(function (v) {
        var record = {};
        for (var i = 0; i < n; i++) {
            var r = fields[i].run(v);
            if (!r.ok) { return r; }
            record[names[i]] = r.value;
        }
        return _Json_ok(record);
    });
}
function _Json_tuple(decoders) {
    var n = decoders.length, items = new Array(n);
    for (var i = 0; i < n; i++) { items[i] = A2($Json$Decode$index, i, decoders[i]); }
    return _Json_decoder(function (v) {
        var values = new Array(n);
        for (var i = 0; i < n; i++) {
            var r = items[i].run(v);
            if (!r.ok) { return r; }
            values[i] = r.value;
        }
        return _Json_ok(n === 2 ? { $: '#2', a: values[0], b: values[1] } : { $: '#3', a: values[0], b: values[1], c: values[2] });
    });
}
var $Json$Decode$map2 = F3(function (f, a, b) { return _Json_mapMany(f, [a, b]); });
var $Json$Decode$map3 = F4(function (f, a, b, c) { return _Json_mapMany(f, [a, b, c]); });
var $Json$Decode$map4 = F5(function (f, a, b, c, d) { return _Json_mapMany(f, [a, b, c, d]); });
var $Json$Decode$map5 = F6(function (f, a, b, c, d, e) { return _Json_mapMany(f, [a, b, c, d, e]); });
var $Json$Decode$map6 = F7(function (f, a, b, c, d, e, g) { return _Json_mapMany(f, [a, b, c, d, e, g]); });
var $Json$Decode$map7 = function (f) { return function (a) { return function (b) { return function (c) { return function (d) { return function (e) { return function (g) { return function (h) { return _Json_mapMany(f, [a, b, c, d, e, g, h]); }; }; }; }; }; }; }; };
var $Json$Decode$map8 = function (f) { return function (a) { return function (b) { return function (c) { return function (d) { return function (e) { return function (g) { return function (h) { return function (i) { return _Json_mapMany(f, [a, b, c, d, e, g, h, i]); }; }; }; }; }; }; }; }; };
var $Json$Decode$andThen = F2(function (f, d) {
    return _Json_decoder(function (v) {
        var r = d.run(v);
        return r.ok ? f(r.value).run(v) : r;
    });
});
var $Json$Decode$decodeValue = F2(_Json_runDecoder);
var $Json$Decode$decodeString = F2(function (decoder, str) {
    try {
        var v = JSON.parse(str);
    } catch (e) {
        return $Result$Err({ $: 'Failure', a: 'This is not valid JSON! ' + e.message, b: str });
    }
    return _Json_runDecoder(decoder, v);
});
// Faithful port of elm/json's errorToString: accumulate a context path
// (prepended, reversed at the leaf), render Failure/OneOf exactly as elm does
// (note the nested-Failure introduction ends with 4 spaces, and oneOf errors
// are indented via `indent`).
function _Json_indentErr(str) { return str.split('\n').join('\n    '); }
function _Json_errorToStringHelp(error, context) {
    switch (error.$) {
        case 'Field': {
            var f = error.a;
            var isSimple = f.length > 0 && /^[a-zA-Z]$/.test(f[0]) && /^[a-zA-Z0-9]*$/.test(f.slice(1));
            var fieldName = isSimple ? '.' + f : "['" + f + "']";
            return _Json_errorToStringHelp(error.b, [fieldName].concat(context));
        }
        case 'Index': {
            return _Json_errorToStringHelp(error.b, ['[' + error.a + ']'].concat(context));
        }
        case 'OneOf': {
            var errors = _List_toArray(error.a);
            var path = context.slice().reverse().join('');
            if (errors.length === 0) {
                return 'Ran into a Json.Decode.oneOf with no possibilities' +
                    (context.length === 0 ? '!' : ' at json' + path);
            }
            if (errors.length === 1) {
                return _Json_errorToStringHelp(errors[0], context);
            }
            var starter = context.length === 0
                ? 'Json.Decode.oneOf'
                : 'The Json.Decode.oneOf at json' + path;
            var parts = [starter + ' failed in the following ' + errors.length + ' ways:'];
            for (var i = 0; i < errors.length; i++) {
                parts.push('\n\n(' + (i + 1) + ') ' + _Json_indentErr($Json$Decode$errorToString(errors[i])));
            }
            return parts.join('\n\n');
        }
        default: {
            var intro = context.length === 0
                ? 'Problem with the given value:\n\n'
                : 'Problem with the value at json' + context.slice().reverse().join('') + ':\n\n    ';
            return intro + _Json_indentErr(A2($Json$Encode$encode, 4, error.b)) + '\n\n' + error.a;
        }
    }
}
var $Json$Decode$errorToString = function (error) {
    return _Json_errorToStringHelp(error, []);
};

var $Json$Encode$string = function (s) { return s; };
var $Json$Encode$int = function (n) { return n; };
var $Json$Encode$float = function (n) { return n; };
var $Json$Encode$bool = function (b) { return b; };
var $Json$Encode$_null = null;
var $Json$Encode$list = F2(function (encodeItem, items) {
    return _List_toArray(items).map(function (x) { return encodeItem(x); });
});
var $Json$Encode$array = F2(function (encodeItem, arr) {
    return _Array_toJsArray(arr).map(function (x) { return encodeItem(x); });
});
var $Json$Encode$set = F2(function (encodeItem, set) {
    return _List_toArray($Set$toList(set)).map(function (x) { return encodeItem(x); });
});
var $Json$Encode$object = function (pairs) {
    var out = {};
    for (var xs = pairs; xs.$ === '::'; xs = xs.b) { var d = xs.d; for (var i = xs.o, n = d.length; i < n; i++) { out[d[i].a] = d[i].b; } }
    return out;
};
var $Json$Encode$dict = F3(function (toKey, toValue, dict) {
    var out = {};
    var arr = _Dict_toArray(dict);
    for (var i = 0; i < arr.length; i++) {
        out[toKey(arr[i].key)] = toValue(arr[i].val);
    }
    return out;
});
var $Json$Encode$encode = F2(function (indent, value) {
    return JSON.stringify(value === undefined ? null : value, null, indent) || 'null';
});

// TASKS — CPS-style: { fork: function (onSuccess, onFailure) }.

function _Task(fork) { return { $: 'Task', fork: fork }; }
// `Task.succeed`/`Task.fail` are pure DATA (tag 0/1 + value), like elm's
// scheduler, so `Task.succeed x == Task.succeed x` is structurally true. Only
// these carry no closure; every other task is a CPS `{ fork }`. `_Task_fork`
// dispatches so the execution model is unchanged.
function _Task_fork(task, ok, err) {
    if (task.tag === 0) { return ok(task.a); }
    if (task.tag === 1) { return err(task.a); }
    return task.fork(ok, err);
}
var $Task$succeed = function (value) { return { $: 'Task', tag: 0, a: value }; };
var $Task$fail = function (error) { return { $: 'Task', tag: 1, a: error }; };
var $Task$andThen = F2(function (f, task) {
    return _Task(function (ok, err) {
        _Task_fork(task, function (a) { _Task_fork(f(a), ok, err); }, err);
    });
});
var $Task$onError = F2(function (f, task) {
    return _Task(function (ok, err) {
        _Task_fork(task, ok, function (x) { _Task_fork(f(x), ok, err); });
    });
});
var $Task$map = F2(function (f, task) {
    return _Task(function (ok, err) {
        _Task_fork(task, function (a) { ok(f(a)); }, err);
    });
});
var $Task$map2 = F3(function (f, ta, tb) {
    return A2($Task$andThen, function (a) {
        return A2($Task$map, function (b) { return A2(f, a, b); }, tb);
    }, ta);
});
var $Task$map3 = F4(function (f, ta, tb, tc) {
    return A2($Task$andThen, function (a) {
        return A3($Task$map2, function (b, c) { return A3(f, a, b, c); }, tb, tc);
    }, ta);
});
var $Task$map4 = F5(function (f, ta, tb, tc, td) {
    return A2($Task$andThen, function (a) {
        return A4($Task$map3, function (b, c, d) { return A4(f, a, b, c, d); }, tb, tc, td);
    }, ta);
});
var $Task$map5 = F6(function (f, ta, tb, tc, td, te) {
    return A2($Task$andThen, function (a) {
        return A5($Task$map4, function (b, c, d, e) { return A5(f, a, b, c, d, e); }, tb, tc, td, te);
    }, ta);
});
var $Task$mapError = F2(function (f, task) {
    return _Task(function (ok, err) {
        _Task_fork(task, ok, function (x) { err(f(x)); });
    });
});
var $Task$sequence = function (tasks) {
    var arr = _List_toArray(tasks);
    return _Task(function (ok, err) {
        var results = [];
        function step(i) {
            if (i >= arr.length) { return ok(_List_fromArray(results)); }
            _Task_fork(arr[i], function (v) { results.push(v); step(i + 1); }, err);
        }
        step(0);
    });
};
var $Task$perform = F2(function (toMsg, task) {
    return { $: 'CmdTask', task: A2($Task$map, toMsg, task) };
});
var $Task$attempt = F2(function (toMsg, task) {
    return {
        $: 'CmdTask',
        task: _Task(function (ok, _err) {
            _Task_fork(task,
                function (v) { ok(toMsg($Result$Ok(v))); },
                function (x) { ok(toMsg($Result$Err(x))); }
            );
        })
    };
});

var $Process$sleep = function (ms) {
    return _Task(function (ok, _err) {
        setTimeout(function () { ok(_Utils_Tuple0); }, ms);
    });
};

// WEBGL TEXTURE (elm-explorations/webgl Elm.Kernel.Texture). `load` fetches an
// image (`new Image()`), and — on first use by the renderer — uploads it to a GL
// texture (`createTexture`, stashed on the returned value; see the SAMPLER_2D
// uniform setter above). It needs a browser (DOM Image + a WebGL context), like
// stock elm. The magnify/minify/wrap args are GL enums; `flipY` a Bool. Non-
// power-of-two sizes are rejected unless clamped + non-mipmapped (a SizeError).
var $Elm$Kernel$Texture$size = function (texture) {
    return { $: '#2', a: texture.width, b: texture.height };
};
var $Elm$Kernel$Texture$load = F6(function (magnify, minify, hWrap, vWrap, flipY, url) {
    var isMipmap = minify !== 9728 && minify !== 9729;
    return _Task(function (ok, err) {
        var img = new Image();
        function createTexture(gl) {
            var texture = gl.createTexture();
            gl.bindTexture(gl.TEXTURE_2D, texture);
            gl.pixelStorei(gl.UNPACK_FLIP_Y_WEBGL, flipY);
            gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, img);
            gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, magnify);
            gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, minify);
            gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, hWrap);
            gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, vWrap);
            if (isMipmap) { gl.generateMipmap(gl.TEXTURE_2D); }
            gl.bindTexture(gl.TEXTURE_2D, null);
            return texture;
        }
        img.onload = function () {
            var width = img.width;
            var height = img.height;
            var widthPot = (width & (width - 1)) === 0;
            var heightPot = (height & (height - 1)) === 0;
            var sizeValid = (widthPot && heightPot)
                || (!isMipmap && hWrap === 33071 && vWrap === 33071);
            if (sizeValid) {
                ok({ $: 'Texture', createTexture: createTexture, width: width, height: height });
            } else {
                err(A2($WebGL$Texture$SizeError, width, height));
            }
        };
        img.onerror = function () { err($WebGL$Texture$LoadError); };
        if (url.slice(0, 5) !== 'data:') { img.crossOrigin = 'Anonymous'; }
        img.src = url;
    });
});

// WEBGL (elm-explorations/webgl Elm.Kernel.WebGL). A faithful port of the
// package's kernel, adapted to alm: chunked lists (via _List_toArray) instead
// of elm cons cells, alm's `.a/.b/.c` constructor-arg layout + full record
// field names (no field mangling), and alm's vdom custom widget node
// (_VirtualDom_custom). Vectors/matrices are elm-explorations/linear-algebra's
// Float64Array reps (indexable / convertible to Float32Array for the GPU).
// Renders in a real browser (or headless Chromium/ANGLE); node has no WebGL.
var _WebGL_guid = 0;

function _WebGL_listEach(fn, list) {
    var arr = _List_toArray(list);
    for (var i = 0; i < arr.length; i++) { fn(arr[i]); }
}
function _WebGL_listLength(list) { return _List_toArray(list).length; }

// Call rAF via the global object so `this` is correct (a bare
// `requestAnimationFrame(cb)` throws "Illegal invocation" under strict-mode
// bundles). The canvas is not in the DOM at render time, so the first draw is
// deferred to the next frame.
function _WebGL_rAF(cb) {
    var g = typeof window !== 'undefined' ? window : (typeof globalThis !== 'undefined' ? globalThis : null);
    if (g && g.requestAnimationFrame) { return g.requestAnimationFrame(cb); }
    return setTimeout(cb, 1000 / 60);
}

function _WebGL_entity(settings, vert, frag, mesh, uniforms) {
    return { $: 'Entity', settings: settings, vert: vert, frag: frag, mesh: mesh, uniforms: uniforms };
}

// --- settings (operate on the gl-state cache + a Setting ctor's args a..k) ---

function _WebGL_enableBlend(cache, setting) {
    var blend = cache.blend;
    blend.toggle = cache.toggle;
    if (!blend.enabled) { cache.gl.enable(cache.gl.BLEND); blend.enabled = true; }
    if (blend.a !== setting.a || blend.d !== setting.d) {
        cache.gl.blendEquationSeparate(setting.a, setting.d);
        blend.a = setting.a; blend.d = setting.d;
    }
    if (blend.b !== setting.b || blend.c !== setting.c || blend.e !== setting.e || blend.f !== setting.f) {
        cache.gl.blendFuncSeparate(setting.b, setting.c, setting.e, setting.f);
        blend.b = setting.b; blend.c = setting.c; blend.e = setting.e; blend.f = setting.f;
    }
    if (blend.g !== setting.g || blend.h !== setting.h || blend.i !== setting.i || blend.j !== setting.j) {
        cache.gl.blendColor(setting.g, setting.h, setting.i, setting.j);
        blend.g = setting.g; blend.h = setting.h; blend.i = setting.i; blend.j = setting.j;
    }
}
function _WebGL_enableDepthTest(cache, setting) {
    var depthTest = cache.depthTest;
    depthTest.toggle = cache.toggle;
    if (!depthTest.enabled) { cache.gl.enable(cache.gl.DEPTH_TEST); depthTest.enabled = true; }
    if (depthTest.a !== setting.a) { cache.gl.depthFunc(setting.a); depthTest.a = setting.a; }
    if (depthTest.b !== setting.b) { cache.gl.depthMask(setting.b); depthTest.b = setting.b; }
    if (depthTest.c !== setting.c || depthTest.d !== setting.d) {
        cache.gl.depthRange(setting.c, setting.d); depthTest.c = setting.c; depthTest.d = setting.d;
    }
}
function _WebGL_enableStencilTest(cache, setting) {
    var stencilTest = cache.stencilTest;
    stencilTest.toggle = cache.toggle;
    if (!stencilTest.enabled) { cache.gl.enable(cache.gl.STENCIL_TEST); stencilTest.enabled = true; }
    var gl = cache.gl;
    if (stencilTest.d !== setting.d || stencilTest.a !== setting.a || stencilTest.b !== setting.b) {
        gl.stencilFuncSeparate(gl.FRONT, setting.d, setting.a, setting.b); stencilTest.d = setting.d;
    }
    if (stencilTest.e !== setting.e || stencilTest.f !== setting.f || stencilTest.g !== setting.g) {
        gl.stencilOpSeparate(gl.FRONT, setting.e, setting.f, setting.g);
        stencilTest.e = setting.e; stencilTest.f = setting.f; stencilTest.g = setting.g;
    }
    if (stencilTest.h !== setting.h || stencilTest.a !== setting.a || stencilTest.b !== setting.b) {
        gl.stencilFuncSeparate(gl.BACK, setting.h, setting.a, setting.b);
        stencilTest.h = setting.h; stencilTest.a = setting.a; stencilTest.b = setting.b;
    }
    if (stencilTest.i !== setting.i || stencilTest.j !== setting.j || stencilTest.k !== setting.k) {
        gl.stencilOpSeparate(gl.BACK, setting.i, setting.j, setting.k);
        stencilTest.i = setting.i; stencilTest.j = setting.j; stencilTest.k = setting.k;
    }
}
function _WebGL_enableScissor(cache, setting) {
    var scissor = cache.scissor;
    scissor.toggle = cache.toggle;
    if (!scissor.enabled) { cache.gl.enable(cache.gl.SCISSOR_TEST); scissor.enabled = true; }
    if (scissor.a !== setting.a || scissor.b !== setting.b || scissor.c !== setting.c || scissor.d !== setting.d) {
        cache.gl.scissor(setting.a, setting.b, setting.c, setting.d);
        scissor.a = setting.a; scissor.b = setting.b; scissor.c = setting.c; scissor.d = setting.d;
    }
}
function _WebGL_enableColorMask(cache, setting) {
    var colorMask = cache.colorMask;
    colorMask.toggle = cache.toggle;
    colorMask.enabled = true;
    if (colorMask.a !== setting.a || colorMask.b !== setting.b || colorMask.c !== setting.c || colorMask.d !== setting.d) {
        cache.gl.colorMask(setting.a, setting.b, setting.c, setting.d);
        colorMask.a = setting.a; colorMask.b = setting.b; colorMask.c = setting.c; colorMask.d = setting.d;
    }
}
function _WebGL_enableCullFace(cache, setting) {
    var cullFace = cache.cullFace;
    cullFace.toggle = cache.toggle;
    if (!cullFace.enabled) { cache.gl.enable(cache.gl.CULL_FACE); cullFace.enabled = true; }
    if (cullFace.a !== setting.a) { cache.gl.cullFace(setting.a); cullFace.a = setting.a; }
}
function _WebGL_enablePolygonOffset(cache, setting) {
    var polygonOffset = cache.polygonOffset;
    polygonOffset.toggle = cache.toggle;
    if (!polygonOffset.enabled) { cache.gl.enable(cache.gl.POLYGON_OFFSET_FILL); polygonOffset.enabled = true; }
    if (polygonOffset.a !== setting.a || polygonOffset.b !== setting.b) {
        cache.gl.polygonOffset(setting.a, setting.b); polygonOffset.a = setting.a; polygonOffset.b = setting.b;
    }
}
function _WebGL_enableSampleCoverage(cache, setting) {
    var sampleCoverage = cache.sampleCoverage;
    sampleCoverage.toggle = cache.toggle;
    if (!sampleCoverage.enabled) { cache.gl.enable(cache.gl.SAMPLE_COVERAGE); sampleCoverage.enabled = true; }
    if (sampleCoverage.a !== setting.a || sampleCoverage.b !== setting.b) {
        cache.gl.sampleCoverage(setting.a, setting.b); sampleCoverage.a = setting.a; sampleCoverage.b = setting.b;
    }
}
function _WebGL_enableSampleAlphaToCoverage(cache) {
    var sampleAlphaToCoverage = cache.sampleAlphaToCoverage;
    sampleAlphaToCoverage.toggle = cache.toggle;
    if (!sampleAlphaToCoverage.enabled) {
        cache.gl.enable(cache.gl.SAMPLE_ALPHA_TO_COVERAGE); sampleAlphaToCoverage.enabled = true;
    }
}

function _WebGL_disableBlend(cache) { if (cache.blend.enabled) { cache.gl.disable(cache.gl.BLEND); cache.blend.enabled = false; } }
function _WebGL_disableDepthTest(cache) { if (cache.depthTest.enabled) { cache.gl.disable(cache.gl.DEPTH_TEST); cache.depthTest.enabled = false; } }
function _WebGL_disableStencilTest(cache) { if (cache.stencilTest.enabled) { cache.gl.disable(cache.gl.STENCIL_TEST); cache.stencilTest.enabled = false; } }
function _WebGL_disableScissor(cache) { if (cache.scissor.enabled) { cache.gl.disable(cache.gl.SCISSOR_TEST); cache.scissor.enabled = false; } }
function _WebGL_disableColorMask(cache) {
    var colorMask = cache.colorMask;
    if (!colorMask.a || !colorMask.b || !colorMask.c || !colorMask.d) {
        cache.gl.colorMask(true, true, true, true);
        colorMask.a = true; colorMask.b = true; colorMask.c = true; colorMask.d = true;
    }
}
function _WebGL_disableCullFace(cache) { cache.gl.disable(cache.gl.CULL_FACE); }
function _WebGL_disablePolygonOffset(cache) { cache.gl.disable(cache.gl.POLYGON_OFFSET_FILL); }
function _WebGL_disableSampleCoverage(cache) { cache.gl.disable(cache.gl.SAMPLE_COVERAGE); }
function _WebGL_disableSampleAlphaToCoverage(cache) { cache.gl.disable(cache.gl.SAMPLE_ALPHA_TO_COVERAGE); }

var _WebGL_settings = ['blend', 'depthTest', 'stencilTest', 'scissor', 'colorMask', 'cullFace', 'polygonOffset', 'sampleCoverage', 'sampleAlphaToCoverage'];
var _WebGL_disableFunctions = [_WebGL_disableBlend, _WebGL_disableDepthTest, _WebGL_disableStencilTest, _WebGL_disableScissor, _WebGL_disableColorMask, _WebGL_disableCullFace, _WebGL_disablePolygonOffset, _WebGL_disableSampleCoverage, _WebGL_disableSampleAlphaToCoverage];

// --- shader/program compilation + attribute/index buffers -------------------

function _WebGL_doCompile(gl, src, type) {
    var shader = gl.createShader(type);
    gl.shaderSource(shader, '#extension GL_OES_standard_derivatives : enable\n' + src);
    gl.compileShader(shader);
    return shader;
}
function _WebGL_doLink(gl, vshader, fshader) {
    var program = gl.createProgram();
    gl.attachShader(program, vshader);
    gl.attachShader(program, fshader);
    gl.linkProgram(program);
    if (!gl.getProgramParameter(program, gl.LINK_STATUS)) {
        throw ('Link failed: ' + gl.getProgramInfoLog(program) +
            '\nvs info-log: ' + gl.getShaderInfoLog(vshader) +
            '\nfs info-log: ' + gl.getShaderInfoLog(fshader));
    }
    return program;
}
function _WebGL_getAttributeInfo(gl, type) {
    switch (type) {
        case gl.FLOAT: return { size: 1, arraySize: 1, type: Float32Array, baseType: gl.FLOAT };
        case gl.FLOAT_VEC2: return { size: 2, arraySize: 1, type: Float32Array, baseType: gl.FLOAT };
        case gl.FLOAT_VEC3: return { size: 3, arraySize: 1, type: Float32Array, baseType: gl.FLOAT };
        case gl.FLOAT_VEC4: return { size: 4, arraySize: 1, type: Float32Array, baseType: gl.FLOAT };
        case gl.FLOAT_MAT4: return { size: 4, arraySize: 4, type: Float32Array, baseType: gl.FLOAT };
        case gl.INT: return { size: 1, arraySize: 1, type: Int32Array, baseType: gl.INT };
    }
}
function _WebGL_doBindAttribute(gl, attribute, mesh, attributes) {
    var elemSize = mesh.a.elemSize;
    var idxKeys = [];
    for (var i = 0; i < elemSize; i++) { idxKeys.push(String.fromCharCode(97 + i)); }
    function dataFill(data, cnt, fillOffset, elem, key) {
        var j;
        if (elemSize === 1) {
            for (j = 0; j < cnt; j++) { data[fillOffset++] = cnt === 1 ? elem[key] : elem[key][j]; }
        } else {
            idxKeys.forEach(function (idx) {
                for (j = 0; j < cnt; j++) { data[fillOffset++] = cnt === 1 ? elem[idx][key] : elem[idx][key][j]; }
            });
        }
    }
    var attributeInfo = _WebGL_getAttributeInfo(gl, attribute.type);
    if (attributeInfo === undefined) { throw new Error('No info available for: ' + attribute.type); }
    var dataIdx = 0;
    var dataOffset = attributeInfo.size * attributeInfo.arraySize * elemSize;
    var array = new attributeInfo.type(_WebGL_listLength(mesh.b) * dataOffset);
    _WebGL_listEach(function (elem) {
        dataFill(array, attributeInfo.size * attributeInfo.arraySize, dataIdx, elem, attributes[attribute.name] || attribute.name);
        dataIdx += dataOffset;
    }, mesh.b);
    var buffer = gl.createBuffer();
    gl.bindBuffer(gl.ARRAY_BUFFER, buffer);
    gl.bufferData(gl.ARRAY_BUFFER, array, gl.STATIC_DRAW);
    return buffer;
}
function _WebGL_doBindSetup(gl, mesh) {
    if (mesh.a.indexSize > 0) {
        var indexBuffer = gl.createBuffer();
        var indices = _WebGL_makeIndexedBuffer(mesh.c, mesh.a.indexSize);
        gl.bindBuffer(gl.ELEMENT_ARRAY_BUFFER, indexBuffer);
        gl.bufferData(gl.ELEMENT_ARRAY_BUFFER, indices, gl.STATIC_DRAW);
        return { numIndices: indices.length, indexBuffer: indexBuffer, buffers: {} };
    }
    return { numIndices: mesh.a.elemSize * _WebGL_listLength(mesh.b), indexBuffer: null, buffers: {} };
}
function _WebGL_makeIndexedBuffer(indicesList, indexSize) {
    var indices = new Uint32Array(_WebGL_listLength(indicesList) * indexSize);
    var fillOffset = 0, i;
    _WebGL_listEach(function (elem) {
        if (indexSize === 1) { indices[fillOffset++] = elem; }
        else { for (i = 0; i < indexSize; i++) { indices[fillOffset++] = elem[String.fromCharCode(97 + i)]; } }
    }, indicesList);
    return indices;
}
function _WebGL_getProgID(vertID, fragID) { return vertID + '#' + fragID; }

// --- draw -------------------------------------------------------------------

function _WebGL_drawGL(model, domNode) {
    var cache = model.cache;
    var gl = cache.gl;
    if (!gl) { return domNode; }

    gl.viewport(0, 0, gl.drawingBufferWidth, gl.drawingBufferHeight);
    if (!cache.depthTest.b) { gl.depthMask(true); cache.depthTest.b = true; }
    if (cache.stencilTest.c !== cache.STENCIL_WRITEMASK) {
        gl.stencilMask(cache.STENCIL_WRITEMASK); cache.stencilTest.c = cache.STENCIL_WRITEMASK;
    }
    _WebGL_disableScissor(cache);
    _WebGL_disableColorMask(cache);
    gl.clear(gl.COLOR_BUFFER_BIT | gl.DEPTH_BUFFER_BIT | gl.STENCIL_BUFFER_BIT);

    function drawEntity(entity) {
        if (_WebGL_listLength(entity.mesh.b) === 0) { return; }
        var progid, program, i, attribute, attribLocation, attributeInfo;

        if (entity.vert.id && entity.frag.id) {
            progid = _WebGL_getProgID(entity.vert.id, entity.frag.id);
            program = cache.programs[progid];
        }
        if (!program) {
            var vshader;
            if (entity.vert.id) { vshader = cache.shaders[entity.vert.id]; } else { entity.vert.id = _WebGL_guid++; }
            if (!vshader) { vshader = _WebGL_doCompile(gl, entity.vert.src, gl.VERTEX_SHADER); cache.shaders[entity.vert.id] = vshader; }
            var fshader;
            if (entity.frag.id) { fshader = cache.shaders[entity.frag.id]; } else { entity.frag.id = _WebGL_guid++; }
            if (!fshader) { fshader = _WebGL_doCompile(gl, entity.frag.src, gl.FRAGMENT_SHADER); cache.shaders[entity.frag.id] = fshader; }
            var glProgram = _WebGL_doLink(gl, vshader, fshader);
            program = {
                glProgram: glProgram,
                attributes: Object.assign({}, entity.vert.attributes, entity.frag.attributes),
                currentUniforms: {}, activeAttributes: [], activeAttributeLocations: []
            };
            program.uniformSetters = _WebGL_createUniformSetters(
                gl, model, program, Object.assign({}, entity.vert.uniforms, entity.frag.uniforms));
            var numActiveAttributes = gl.getProgramParameter(glProgram, gl.ACTIVE_ATTRIBUTES);
            for (i = 0; i < numActiveAttributes; i++) {
                var attr = gl.getActiveAttrib(glProgram, i);
                program.activeAttributes.push(attr);
                program.activeAttributeLocations.push(gl.getAttribLocation(glProgram, attr.name));
            }
            progid = _WebGL_getProgID(entity.vert.id, entity.frag.id);
            cache.programs[progid] = program;
        }
        if (cache.lastProgId !== progid) { gl.useProgram(program.glProgram); cache.lastProgId = progid; }
        _WebGL_setUniforms(program.uniformSetters, entity.uniforms);

        var buffer = cache.buffers.get(entity.mesh);
        if (!buffer) { buffer = _WebGL_doBindSetup(gl, entity.mesh); cache.buffers.set(entity.mesh, buffer); }

        for (i = 0; i < program.activeAttributes.length; i++) {
            attribute = program.activeAttributes[i];
            attribLocation = program.activeAttributeLocations[i];
            if (buffer.buffers[attribute.name] === undefined) {
                buffer.buffers[attribute.name] = _WebGL_doBindAttribute(gl, attribute, entity.mesh, program.attributes);
            }
            gl.bindBuffer(gl.ARRAY_BUFFER, buffer.buffers[attribute.name]);
            attributeInfo = _WebGL_getAttributeInfo(gl, attribute.type);
            if (attributeInfo.arraySize === 1) {
                gl.enableVertexAttribArray(attribLocation);
                gl.vertexAttribPointer(attribLocation, attributeInfo.size, attributeInfo.baseType, false, 0, 0);
            } else {
                var offset = attributeInfo.size * 4;
                var stride = offset * attributeInfo.arraySize;
                for (var m = 0; m < attributeInfo.arraySize; m++) {
                    gl.enableVertexAttribArray(attribLocation + m);
                    gl.vertexAttribPointer(attribLocation + m, attributeInfo.size, attributeInfo.baseType, false, stride, offset * m);
                }
            }
        }

        cache.toggle = !cache.toggle;
        _WebGL_listEach($WebGL$Internal$enableSetting(cache), entity.settings);
        for (i = 0; i < _WebGL_settings.length; i++) {
            var setting = cache[_WebGL_settings[i]];
            if (setting.toggle !== cache.toggle && setting.enabled) {
                _WebGL_disableFunctions[i](cache);
                setting.enabled = false; setting.toggle = cache.toggle;
            }
        }

        if (buffer.indexBuffer) {
            gl.bindBuffer(gl.ELEMENT_ARRAY_BUFFER, buffer.indexBuffer);
            gl.drawElements(entity.mesh.a.mode, buffer.numIndices, gl.UNSIGNED_INT, 0);
        } else {
            gl.drawArrays(entity.mesh.a.mode, 0, buffer.numIndices);
        }
    }

    _WebGL_listEach(drawEntity, model.entities);
    return domNode;
}

function _WebGL_createUniformSetters(gl, model, program, uniformsMap) {
    var glProgram = program.glProgram;
    var currentUniforms = program.currentUniforms;
    var textureCounter = 0;
    var cache = model.cache;
    function createUniformSetter(glProgram, uniform) {
        var uniformName = uniform.name;
        var uniformLocation = gl.getUniformLocation(glProgram, uniformName);
        switch (uniform.type) {
            case gl.INT: return function (value) { if (currentUniforms[uniformName] !== value) { gl.uniform1i(uniformLocation, value); currentUniforms[uniformName] = value; } };
            case gl.FLOAT: return function (value) { if (currentUniforms[uniformName] !== value) { gl.uniform1f(uniformLocation, value); currentUniforms[uniformName] = value; } };
            case gl.FLOAT_VEC2: return function (value) { if (currentUniforms[uniformName] !== value) { gl.uniform2f(uniformLocation, value[0], value[1]); currentUniforms[uniformName] = value; } };
            case gl.FLOAT_VEC3: return function (value) { if (currentUniforms[uniformName] !== value) { gl.uniform3f(uniformLocation, value[0], value[1], value[2]); currentUniforms[uniformName] = value; } };
            case gl.FLOAT_VEC4: return function (value) { if (currentUniforms[uniformName] !== value) { gl.uniform4f(uniformLocation, value[0], value[1], value[2], value[3]); currentUniforms[uniformName] = value; } };
            case gl.FLOAT_MAT4: return function (value) { if (currentUniforms[uniformName] !== value) { gl.uniformMatrix4fv(uniformLocation, false, new Float32Array(value)); currentUniforms[uniformName] = value; } };
            case gl.SAMPLER_2D:
                var currentTexture = textureCounter++;
                return function (texture) {
                    gl.activeTexture(gl.TEXTURE0 + currentTexture);
                    var tex = cache.textures.get(texture);
                    if (!tex) { tex = texture.createTexture(gl); cache.textures.set(texture, tex); }
                    gl.bindTexture(gl.TEXTURE_2D, tex);
                    if (currentUniforms[uniformName] !== texture) { gl.uniform1i(uniformLocation, currentTexture); currentUniforms[uniformName] = texture; }
                };
            case gl.BOOL: return function (value) { if (currentUniforms[uniformName] !== value) { gl.uniform1i(uniformLocation, value); currentUniforms[uniformName] = value; } };
            default: return function () { };
        }
    }
    var uniformSetters = {};
    var numUniforms = gl.getProgramParameter(glProgram, gl.ACTIVE_UNIFORMS);
    for (var i = 0; i < numUniforms; i++) {
        var uniform = gl.getActiveUniform(glProgram, i);
        uniformSetters[uniformsMap[uniform.name] || uniform.name] = createUniformSetter(glProgram, uniform);
    }
    return uniformSetters;
}
function _WebGL_setUniforms(setters, values) {
    Object.keys(values).forEach(function (name) {
        var setter = setters[name];
        if (setter) { setter(values[name]); }
    });
}

// --- options (context attributes + scene settings) --------------------------

function _WebGL_enableAlpha(options, option) { options.contextAttributes.alpha = true; options.contextAttributes.premultipliedAlpha = option.a; }
function _WebGL_enableDepth(options, option) { options.contextAttributes.depth = true; options.sceneSettings.push(function (gl) { gl.clearDepth(option.a); }); }
function _WebGL_enableStencil(options, option) { options.contextAttributes.stencil = true; options.sceneSettings.push(function (gl) { gl.clearStencil(option.a); }); }
function _WebGL_enableAntialias(options, option) { options.contextAttributes.antialias = true; }
function _WebGL_enableClearColor(options, option) { options.sceneSettings.push(function (gl) { gl.clearColor(option.a, option.b, option.c, option.d); }); }
function _WebGL_enablePreserveDrawingBuffer(options, option) { options.contextAttributes.preserveDrawingBuffer = true; }

// --- the virtual-dom widget -------------------------------------------------

function _WebGL_render(model) {
    var options = {
        contextAttributes: { alpha: false, depth: false, stencil: false, antialias: false, premultipliedAlpha: false, preserveDrawingBuffer: false },
        sceneSettings: []
    };
    _WebGL_listEach(function (option) { return A2($WebGL$Internal$enableOption, options, option); }, model.options);

    var canvas = _VirtualDom_doc.createElement('canvas');
    var gl = canvas.getContext && (
        canvas.getContext('webgl', options.contextAttributes) ||
        canvas.getContext('experimental-webgl', options.contextAttributes));

    if (gl && typeof WeakMap !== 'undefined') {
        options.sceneSettings.forEach(function (sceneSetting) { sceneSetting(gl); });
        gl.getExtension('OES_standard_derivatives');
        gl.getExtension('OES_element_index_uint');
        model.cache.gl = gl;
        model.cache.toggle = false;
        model.cache.blend = { enabled: false, toggle: false };
        model.cache.depthTest = { enabled: false, toggle: false };
        model.cache.stencilTest = { enabled: false, toggle: false };
        model.cache.scissor = { enabled: false, toggle: false };
        model.cache.colorMask = { enabled: false, toggle: false };
        model.cache.cullFace = { enabled: false, toggle: false };
        model.cache.polygonOffset = { enabled: false, toggle: false };
        model.cache.sampleCoverage = { enabled: false, toggle: false };
        model.cache.sampleAlphaToCoverage = { enabled: false, toggle: false };
        model.cache.shaders = [];
        model.cache.programs = {};
        model.cache.lastProgId = null;
        model.cache.buffers = new WeakMap();
        model.cache.textures = new WeakMap();
        model.cache.STENCIL_WRITEMASK = gl.getParameter(gl.STENCIL_WRITEMASK);
        // Draw in an animation frame, because the canvas is not in the DOM yet.
        _WebGL_rAF(function () { return _WebGL_drawGL(model, canvas); });
    } else {
        canvas = _VirtualDom_doc.createElement('div');
        canvas.innerHTML = '<a href="https://get.webgl.org/">Enable WebGL</a> to see this content!';
    }
    return canvas;
}
function _WebGL_diff(oldModel, newModel) {
    newModel.cache = oldModel.cache;
    return function (domNode) { return _WebGL_drawGL(newModel, domNode); };
}

// --- exported kernel surface ------------------------------------------------

var $Elm$Kernel$WebGL$entity = F5(_WebGL_entity);
var $Elm$Kernel$WebGL$toHtml = F3(function (options, factList, entities) {
    return _VirtualDom_custom(factList, { entities: entities, cache: {}, options: options }, _WebGL_render, _WebGL_diff);
});
var $Elm$Kernel$WebGL$enableBlend = F2(_WebGL_enableBlend);
var $Elm$Kernel$WebGL$enableDepthTest = F2(_WebGL_enableDepthTest);
var $Elm$Kernel$WebGL$enableStencilTest = F2(_WebGL_enableStencilTest);
var $Elm$Kernel$WebGL$enableScissor = F2(_WebGL_enableScissor);
var $Elm$Kernel$WebGL$enableColorMask = F2(_WebGL_enableColorMask);
var $Elm$Kernel$WebGL$enableCullFace = F2(_WebGL_enableCullFace);
var $Elm$Kernel$WebGL$enablePolygonOffset = F2(_WebGL_enablePolygonOffset);
var $Elm$Kernel$WebGL$enableSampleCoverage = F2(_WebGL_enableSampleCoverage);
var $Elm$Kernel$WebGL$enableSampleAlphaToCoverage = function (cache) { _WebGL_enableSampleAlphaToCoverage(cache); return _Utils_Tuple0; };
var $Elm$Kernel$WebGL$enableAlpha = F2(_WebGL_enableAlpha);
var $Elm$Kernel$WebGL$enableDepth = F2(_WebGL_enableDepth);
var $Elm$Kernel$WebGL$enableStencil = F2(_WebGL_enableStencil);
var $Elm$Kernel$WebGL$enableAntialias = F2(_WebGL_enableAntialias);
var $Elm$Kernel$WebGL$enableClearColor = F2(_WebGL_enableClearColor);
var $Elm$Kernel$WebGL$enablePreserveDrawingBuffer = F2(_WebGL_enablePreserveDrawingBuffer);

var $Terminal$writeLine = function (s) { return { $: 'CmdWrite', s: s }; };

// TIME

// Build a `Time.Posix` value in the bundled Time module's ctor representation
// (`Posix Int` → `{$:'Posix', a}`). Used by kernel values that yield a Posix
// without going through the Time module — `File.lastModified` and the
// animation-frame subscription.
function _Time_posix(ms) { return { $: 'Posix', a: ms }; }

// Time kernel primitives. Posix/Zone, the calendar math, and `Time.every` now
// come from the bundled Time effect module (builtin_src/Time.elm); only these
// four primitives are kernel. `now`/`here`/`getZoneName` build the source ctor
// reps via the module's own `millisToPosix`/`customZone`/`Name`/`Offset`.
// `setInterval` is a cancellable timer task: its fork returns a canceller that
// `Process.kill` invokes when the Time manager drops a subscription.
var $Elm$Kernel$Time$now = function (millisToPosix) {
    return _Task(function (ok) { ok(millisToPosix(Date.now())); });
};
var $Elm$Kernel$Time$here = function (_unit) {
    return _Task(function (ok) {
        ok(A2($Time$customZone, -new Date().getTimezoneOffset(), _List_fromArray([])));
    });
};
var $Elm$Kernel$Time$getZoneName = function (_unit) {
    return _Task(function (ok) {
        try {
            ok($Time$Name(Intl.DateTimeFormat().resolvedOptions().timeZone));
        } catch (e) {
            ok($Time$Offset(-new Date().getTimezoneOffset()));
        }
    });
};
var $Elm$Kernel$Time$setInterval = F2(function (interval, task) {
    return _Task(function (_ok) {
        var id = setInterval(function () { _Task_fork(task, function () {}, function () {}); }, interval);
        return function () { clearInterval(id); };
    });
});

// HTTP — fetch-based. The `Header`/`Body`/`Part`/`Expect`/`Resolver` builders,
// requests, progress `track`, and `cancel` come from the bundled Http effect
// module (builtin_src/Http.elm); these `Elm.Kernel.Http.*` primitives are the
// pure builders it delegates to (representation unchanged) plus `toTask`
// (a cancellable request driven by the manager) and `mapExpect` (for cmdMap).

var $Elm$Kernel$Http$header = F2(function (name, value) { return { name: name, value: value }; });
var $Elm$Kernel$Http$emptyBody = { contentType: null, content: null };
var $Elm$Kernel$Http$stringBody = F2(function (contentType, content) {
    return { contentType: contentType, content: content };
});
var $Elm$Kernel$Http$fileBody = function (file) {
    return { contentType: file.type || 'application/octet-stream', content: file };
};
var $Elm$Kernel$Http$jsonBody = function (value) {
    return { contentType: 'application/json', content: JSON.stringify(value) };
};
var $Elm$Kernel$Http$stringPart = F2(function (name, value) { return { $: 'StringPart', name: name, value: value }; });
var $Elm$Kernel$Http$filePart = F2(function (name, file) { return { $: 'FilePart', name: name, file: file }; });
var $Elm$Kernel$Http$multipartBody = function (parts) {
    return { contentType: 'multipart', parts: _List_toArray(parts) };
};
var $Elm$Kernel$Http$expectString = function (toMsg) {
    return { toMsg: toMsg, handle: function (response) {
        return _Http_defaultHandle(response, function (body) { return $Result$Ok(body); });
    } };
};
var $Elm$Kernel$Http$expectWhatever = function (toMsg) {
    return { toMsg: toMsg, handle: function (response) {
        return _Http_defaultHandle(response, function (_body) { return $Result$Ok(_Utils_Tuple0); });
    } };
};
var $Elm$Kernel$Http$expectStringResponse = F2(function (toMsg, toResult) {
    return { toMsg: toMsg, handle: function (response) { return toResult(response); } };
});
var $Elm$Kernel$Http$expectBytes = F2(function (toMsg, _decoder) {
    return { toMsg: toMsg, handle: function (response) {
        return _Http_defaultHandle(response, function (body) { return $Result$Ok(body); });
    } };
});
var $Elm$Kernel$Http$expectBytesResponse = F2(function (toMsg, toResult) {
    return { toMsg: toMsg, handle: function (response) { return toResult(response); } };
});
var $Elm$Kernel$Http$bytesBody = F2(function (mime, bytes) { return { $: 'StringBody', mime: mime, body: bytes }; });
var $Elm$Kernel$Http$bytesPart = F3(function (name, mime, bytes) { return { $: 'Part', name: name, mime: mime, body: bytes }; });
var $Elm$Kernel$Http$expectJson = F2(function (toMsg, decoder) {
    return { toMsg: toMsg, handle: function (response) {
        return _Http_defaultHandle(response, function (body) {
            var r = A2($Json$Decode$decodeString, decoder, body);
            return r.$ === 'Ok'
                ? r
                : $Result$Err({ $: 'BadBody', a: $Json$Decode$errorToString(r.a) });
        });
    } };
});
// mapExpect f expect : map the toMsg inside an Expect (used by the source's
// cmdMap). The handle (response → Result) is unchanged.
var $Elm$Kernel$Http$mapExpect = F2(function (f, expect) {
    return {
        toMsg: function (x) { return f(expect.toMsg(x)); },
        handle: expect.handle
    };
});
function _Http_defaultHandle(response, onGood) {
    switch (response.$) {
        case 'BadUrl_': return $Result$Err({ $: 'BadUrl', a: response.a });
        case 'Timeout_': return $Result$Err({ $: 'Timeout' });
        case 'NetworkError_': return $Result$Err({ $: 'NetworkError' });
        case 'BadStatus_': return $Result$Err({ $: 'BadStatus', a: response.a.statusCode });
        default: return onGood(response.b);
    }
}
function _Http_makeTask(config, handle) {
    return _Task(function (ok, _err) {
        var headers = {};
        for (var i = 0; i < config.headers.length; i++) {
            headers[config.headers[i].name] = config.headers[i].value;
        }
        var body = null;
        if (config.body.contentType === 'multipart') {
            var form = new FormData();
            config.body.parts.forEach(function (part) {
                if (part.$ === 'StringPart') { form.append(part.name, part.value); }
                else { form.append(part.name, part.file); }
            });
            body = form;
        } else if (config.body.content !== null) {
            body = config.body.content;
            if (config.body.contentType) { headers['Content-Type'] = config.body.contentType; }
        }
        var controller = typeof AbortController !== 'undefined' ? new AbortController() : null;
        var timer = null;
        if (config.timeout && config.timeout.$ === 'Just' && controller) {
            timer = setTimeout(function () { controller.abort(); }, config.timeout.a);
        }
        fetch(config.url, {
            method: config.method,
            headers: headers,
            body: config.method === 'GET' || config.method === 'HEAD' ? undefined : body,
            signal: controller ? controller.signal : undefined
        }).then(function (response) {
            return response.text().then(function (text) {
                if (timer) { clearTimeout(timer); }
                var metadata = {
                    url: response.url,
                    statusCode: response.status,
                    statusText: response.statusText,
                    headers: $Dict$empty
                };
                ok(response.ok
                    ? { $: 'GoodStatus_', a: metadata, b: text }
                    : { $: 'BadStatus_', a: metadata, b: text });
            });
        }).catch(function (e) {
            if (timer) { clearTimeout(timer); }
            ok(e.name === 'AbortError' ? { $: 'Timeout_' } : { $: 'NetworkError_' });
        });
        // Canceller: `Process.kill` (via the spawn/kill mechanism) aborts the
        // in-flight fetch. Also clears the timeout so no late fire leaks.
        return function () {
            if (controller) { controller.abort(); }
            if (timer) { clearTimeout(timer); }
        };
    });
}
var $Elm$Kernel$Http$stringResolver = function (toResult) { return { toResult: toResult }; };
var $Elm$Kernel$Http$bytesResolver = function (toResult) { return { toResult: toResult }; };
var $Elm$Kernel$Http$task = function (config) {
    var cfg = {
        method: config.method,
        headers: _List_toArray(config.headers),
        url: config.url,
        body: config.body,
        timeout: config.timeout
    };
    return A2($Task$andThen, function (response) {
        var r = config.resolver.toResult(response);
        return r.$ === 'Ok' ? $Task$succeed(r.a) : $Task$fail(r.a);
    }, _Http_makeTask(cfg, null));
};
// toTask(router, sendToApp, req) : run a request as a cancellable task the Http
// manager spawns. On response, apply the Expect's `handle` → Result, `toMsg` →
// msg, and send it to the app; the task's binding returns a canceller (abort)
// that `Process.kill` invokes. `req.headers` is an Elm `List Header` (from the
// bundled source), converted to the array `_Http_makeTask` expects.
var $Elm$Kernel$Http$toTask = F3(function (_router, sendToApp, req) {
    return _Task(function (ok) {
        var cfg = {
            method: req.method,
            headers: _List_toArray(req.headers),
            url: req.url,
            body: req.body,
            timeout: req.timeout
        };
        var cancelled = false;
        var abort = _Task_fork(_Http_makeTask(cfg, null), function (response) {
            if (cancelled) { return; }
            var result = req.expect.handle(response);
            _Task_fork(sendToApp(req.expect.toMsg(result)), function () {}, function () {});
            ok(_Utils_Tuple0);
        }, function () { ok(_Utils_Tuple0); });
        return function () {
            cancelled = true;
            if (typeof abort === 'function') { abort(); }
        };
    });
});

// FILE

var $File$decoder = _Json_decoder(function (v) {
    return v && typeof v === 'object' ? _Json_ok(v) : _Json_expecting('a FILE', v);
});
var $File$name = function (file) { return file.name; };
var $File$size = function (file) { return file.size; };
var $File$mime = function (file) { return file.type; };
var $File$lastModified = function (file) { return _Time_posix(file.lastModified || 0); };
var $File$toString = function (file) {
    return _Task(function (ok, _err) {
        if (file && typeof file.text === 'function') { file.text().then(ok); } else { ok(''); }
    });
};
var $File$toUrl = function (file) {
    return _Task(function (ok, _err) {
        if (typeof FileReader !== 'undefined') {
            var r = new FileReader();
            r.onload = function () { ok(r.result); };
            r.readAsDataURL(file);
        } else { ok(''); }
    });
};
var $File$toBytes = function (_file) {
    return _Task(function (ok, _err) { ok(null); });
};

// URL

var $Url$percentEncode = function (s) { return encodeURIComponent(s); };
var $Url$percentDecode = function (s) {
    try { return $Maybe$Just(decodeURIComponent(s)); }
    catch (e) { return $Maybe$Nothing; }
};
function _Url_chompPort(protocol, params, frag, authority, path) {
    var i = authority.indexOf(':');
    if (i < 0) {
        return $Maybe$Just({ protocol: protocol, host: authority, port_: $Maybe$Nothing, path: path, query: params, fragment: frag });
    }
    var portNum = $String$toInt(authority.slice(i + 1));
    if (portNum.$ !== 'Just') { return $Maybe$Nothing; }
    return $Maybe$Just({ protocol: protocol, host: authority.slice(0, i), port_: portNum, path: path, query: params, fragment: frag });
}
function _Url_chompAfterAuthority(protocol, params, frag, authority, path) {
    if (authority === '') { return $Maybe$Nothing; }
    var i = authority.indexOf('@');
    if (i < 0) { return _Url_chompPort(protocol, params, frag, authority, path); }
    return _Url_chompPort(protocol, params, frag, authority.slice(i + 1), path);
}
function _Url_chompBeforeQuery(protocol, params, frag, str) {
    if (str === '') { return $Maybe$Nothing; }
    var i = str.indexOf('/');
    // elm defaults a pathless URL to "/" (so "https://x.com" -> path "/").
    if (i < 0) { return _Url_chompAfterAuthority(protocol, params, frag, str, '/'); }
    return _Url_chompAfterAuthority(protocol, params, frag, str.slice(0, i), str.slice(i));
}
function _Url_chompBeforeFragment(protocol, frag, str) {
    if (str === '') { return $Maybe$Nothing; }
    var i = str.indexOf('?');
    if (i < 0) { return _Url_chompBeforeQuery(protocol, $Maybe$Nothing, frag, str); }
    return _Url_chompBeforeQuery(protocol, $Maybe$Just(str.slice(i + 1)), frag, str.slice(0, i));
}
function _Url_chompAfterProtocol(protocol, str) {
    if (str === '') { return $Maybe$Nothing; }
    var i = str.indexOf('#');
    if (i < 0) { return _Url_chompBeforeFragment(protocol, $Maybe$Nothing, str); }
    return _Url_chompBeforeFragment(protocol, $Maybe$Just(str.slice(i + 1)), str.slice(0, i));
}
var $Url$fromString = function (str) {
    if (str.indexOf('http://') === 0) { return _Url_chompAfterProtocol({ $: 'Http' }, str.slice(7)); }
    if (str.indexOf('https://') === 0) { return _Url_chompAfterProtocol({ $: 'Https' }, str.slice(8)); }
    return $Maybe$Nothing;
};
var $Url$toString = function (url) {
    var s = (url.protocol.$ === 'Https' ? 'https' : 'http') + '://' + url.host;
    if (url.port_.$ === 'Just') { s += ':' + url.port_.a; }
    s += url.path;
    if (url.query.$ === 'Just') { s += '?' + url.query.a; }
    if (url.fragment.$ === 'Just') { s += '#' + url.fragment.a; }
    return s;
};

// BROWSER.DOM

function _Dom_byId(id, andThen) {
    return _Task(function (ok, err) {
        var node = typeof document !== 'undefined' && document.getElementById
            ? document.getElementById(id)
            : null;
        if (!node) { return err({ $: 'NotFound', a: id }); }
        ok(andThen(node));
    });
}
var $Browser$Dom$focus = function (id) {
    return _Dom_byId(id, function (node) {
        if (node.focus) { node.focus(); }
        return _Utils_Tuple0;
    });
};
var $Browser$Dom$blur = function (id) {
    return _Dom_byId(id, function (node) {
        if (node.blur) { node.blur(); }
        return _Utils_Tuple0;
    });
};
var $Browser$Dom$getViewport = _Task(function (ok, _err) {
    var w = typeof window !== 'undefined' ? window : { pageXOffset: 0, pageYOffset: 0, innerWidth: 0, innerHeight: 0 };
    ok({
        scene: { width: w.innerWidth || 0, height: w.innerHeight || 0 },
        viewport: { x: w.pageXOffset || 0, y: w.pageYOffset || 0, width: w.innerWidth || 0, height: w.innerHeight || 0 }
    });
});
var $Browser$Dom$setViewport = F2(function (x, y) {
    return _Task(function (ok, _err) {
        if (typeof window !== 'undefined' && window.scroll) { window.scroll(x, y); }
        ok(_Utils_Tuple0);
    });
});
var $Browser$Dom$getViewportOf = function (id) {
    return _Dom_byId(id, function (node) {
        return {
            scene: { width: node.scrollWidth || 0, height: node.scrollHeight || 0 },
            viewport: {
                x: node.scrollLeft || 0, y: node.scrollTop || 0,
                width: node.clientWidth || 0, height: node.clientHeight || 0
            }
        };
    });
};
var $Browser$Dom$setViewportOf = F3(function (id, x, y) {
    return _Dom_byId(id, function (node) {
        node.scrollLeft = x;
        node.scrollTop = y;
        return _Utils_Tuple0;
    });
});
var $Browser$Dom$getElement = function (id) {
    return _Dom_byId(id, function (node) {
        var rect = node.getBoundingClientRect ? node.getBoundingClientRect() : { left: 0, top: 0, width: 0, height: 0 };
        var x = typeof window !== 'undefined' ? window.pageXOffset : 0;
        var y = typeof window !== 'undefined' ? window.pageYOffset : 0;
        return {
            scene: { width: 0, height: 0 },
            viewport: { x: x, y: y, width: 0, height: 0 },
            element: { x: x + rect.left, y: y + rect.top, width: rect.width, height: rect.height }
        };
    });
};

// BROWSER.EVENTS

function _Browser_on(name, decoder) {
    return { $: 'SubDom', name: name, decoder: decoder };
}
var $Browser$Events$onKeyDown = function (d) { return _Browser_on('keydown', d); };
var $Browser$Events$onKeyUp = function (d) { return _Browser_on('keyup', d); };
var $Browser$Events$onKeyPress = function (d) { return _Browser_on('keypress', d); };
var $Browser$Events$onClick = function (d) { return _Browser_on('click', d); };
var $Browser$Events$onMouseMove = function (d) { return _Browser_on('mousemove', d); };
var $Browser$Events$onMouseDown = function (d) { return _Browser_on('mousedown', d); };
var $Browser$Events$onMouseUp = function (d) { return _Browser_on('mouseup', d); };
var $Browser$Events$onResize = function (toMsg) {
    return _Browser_on('resize', _Json_decoder(function (_e) {
        var w = typeof window !== 'undefined' ? window : { innerWidth: 0, innerHeight: 0 };
        return _Json_ok(A2(toMsg, w.innerWidth, w.innerHeight));
    }));
};
var $Browser$Events$onAnimationFrameDelta = function (toMsg) {
    return { $: 'SubAnimation', toMsg: toMsg, delta: true };
};
var $Browser$Events$onAnimationFrame = function (toMsg) {
    return { $: 'SubAnimation', toMsg: toMsg, delta: false };
};
var $Browser$Events$onVisibilityChange = function (toMsg) {
    return _Browser_on('visibilitychange', _Json_decoder(function (_e) {
        var hidden = typeof document !== 'undefined' && document.hidden;
        return _Json_ok(toMsg(hidden ? $Browser$Events$Hidden : $Browser$Events$Visible));
    }));
};

// BROWSER.NAVIGATION

var $Browser$Navigation$load = function (url) { return { $: 'CmdLoad', url: url }; };
var $Browser$Navigation$reload = { $: 'CmdReload' };
var $Browser$Navigation$reloadAndSkipCache = { $: 'CmdReload' };

// RANDOM — generators as seed -> [value, seed] functions.

// Elm's PCG-XSH-RR (from elm/random) — a Seed is { a: state, b: incr }, both
// uint32. Ported op-for-op so generated random sequences (and thus fuzz-test
// inputs) match elm bit-for-bit.
// Random kernel primitives. Generator/Seed and the manager come from the
// bundled Random effect module (builtin_src/Random.elm); these are the
// pure-generator intrinsics it delegates to (representation unchanged).
function _Random_peel(seed) {
    var state = seed.a;
    var word = (state ^ (state >>> (((state >>> 28) + 4) | 0))) * 277803737;
    return ((word >>> 22) ^ word) >>> 0;
}
function _Random_nextSeed(seed) {
    return { $: 'Seed', a: (seed.a * 1664525 + seed.b) >>> 0, b: seed.b };
}
function _Random_gen(fn) { return { $: 'Generator', gen: fn }; }
var $Elm$Kernel$Random$initialSeed = function (x) {
    var seed1 = _Random_nextSeed({ $: 'Seed', a: 0, b: 1013904223 });
    var state2 = (seed1.a + x) >>> 0;
    return _Random_nextSeed({ $: 'Seed', a: state2, b: seed1.b });
};
var $Elm$Kernel$Random$int = F2(function (a, b) {
    return _Random_gen(function (seed0) {
        var lo = a < b ? a : b;
        var hi = a < b ? b : a;
        var range = hi - lo + 1;
        if (((range - 1) & range) === 0) {
            return [(((range - 1) & _Random_peel(seed0)) >>> 0) + lo, _Random_nextSeed(seed0)];
        }
        var threshold = ((-range >>> 0) % range) >>> 0;
        var seed = seed0;
        for (;;) {
            var x = _Random_peel(seed);
            var seedN = _Random_nextSeed(seed);
            if (x < threshold) { seed = seedN; continue; }
            return [(x % range) + lo, seedN];
        }
    });
});
var $Elm$Kernel$Random$float = F2(function (a, b) {
    return _Random_gen(function (seed0) {
        var seed1 = _Random_nextSeed(seed0);
        var n0 = _Random_peel(seed0);
        var n1 = _Random_peel(seed1);
        var hi = (n0 & 0x03FFFFFF) * 1.0;
        var lo = (n1 & 0x07FFFFFF) * 1.0;
        var val = ((hi * 134217728.0) + lo) / 9007199254740992.0;
        var range = Math.abs(b - a);
        return [val * range + a, _Random_nextSeed(seed1)];
    });
});
var $Elm$Kernel$Random$constant = function (x) {
    return _Random_gen(function (seed) { return [x, seed]; });
};
var $Elm$Kernel$Random$map = F2(function (f, g) {
    return _Random_gen(function (seed) {
        var r = g.gen(seed);
        return [f(r[0]), r[1]];
    });
});
var $Elm$Kernel$Random$map2 = F3(function (f, ga, gb) {
    return _Random_gen(function (seed) {
        var ra = ga.gen(seed);
        var rb = gb.gen(ra[1]);
        return [A2(f, ra[0], rb[0]), rb[1]];
    });
});
var $Elm$Kernel$Random$map3 = F4(function (f, ga, gb, gc) {
    return _Random_gen(function (seed) {
        var ra = ga.gen(seed), rb = gb.gen(ra[1]), rc = gc.gen(rb[1]);
        return [A3(f, ra[0], rb[0], rc[0]), rc[1]];
    });
});
var $Elm$Kernel$Random$map4 = F5(function (f, ga, gb, gc, gd) {
    return _Random_gen(function (seed) {
        var ra = ga.gen(seed), rb = gb.gen(ra[1]), rc = gc.gen(rb[1]), rd = gd.gen(rc[1]);
        return [A4(f, ra[0], rb[0], rc[0], rd[0]), rd[1]];
    });
});
var $Elm$Kernel$Random$map5 = F6(function (f, ga, gb, gc, gd, ge) {
    return _Random_gen(function (seed) {
        var ra = ga.gen(seed), rb = gb.gen(ra[1]), rc = gc.gen(rb[1]), rd = gd.gen(rc[1]), re = ge.gen(rd[1]);
        return [A5(f, ra[0], rb[0], rc[0], rd[0], re[0]), re[1]];
    });
});
var $Elm$Kernel$Random$andThen = F2(function (f, g) {
    return _Random_gen(function (seed) {
        var r = g.gen(seed);
        return f(r[0]).gen(r[1]);
    });
});
var $Elm$Kernel$Random$lazy = function (thunk) {
    return _Random_gen(function (seed) { return thunk(_Utils_Tuple0).gen(seed); });
};
var $Elm$Kernel$Random$pair = F2(function (ga, gb) {
    return _Random_gen(function (seed) {
        var ra = ga.gen(seed), rb = gb.gen(ra[1]);
        return [{ $: '#2', a: ra[0], b: rb[0] }, rb[1]];
    });
});
var $Elm$Kernel$Random$weighted = F2(function (first, others) {
    var pairs = [first].concat(_List_toArray(others));
    var total = 0;
    for (var i = 0; i < pairs.length; i++) { total += Math.abs(pairs[i].a); }
    return A2($Elm$Kernel$Random$map, function (countdown) {
        var acc = 0;
        for (var j = 0; j < pairs.length; j++) {
            acc += Math.abs(pairs[j].a);
            if (countdown <= acc) { return pairs[j].b; }
        }
        return pairs[pairs.length - 1].b;
    }, A2($Elm$Kernel$Random$float, 0, total));
});
var $Elm$Kernel$Random$uniform = F2(function (head, rest) {
    var vals = [head].concat(_List_toArray(rest));
    return A2($Elm$Kernel$Random$map, function (countdown) {
        var acc = 0;
        for (var j = 0; j < vals.length; j++) { acc += 1; if (countdown <= acc) { return vals[j]; } }
        return vals[vals.length - 1];
    }, A2($Elm$Kernel$Random$float, 0, vals.length));
});
var $Elm$Kernel$Random$independentSeed = _Random_gen(function (seed0) {
    var gen = A2($Elm$Kernel$Random$int, 0, 0xFFFFFFFF);
    var r1 = gen.gen(seed0), r2 = gen.gen(r1[1]), r3 = gen.gen(r2[1]);
    var newSeed = _Random_nextSeed({ $: 'Seed', a: r1[0], b: ((1 | (r2[0] ^ r3[0])) >>> 0) });
    return [newSeed, r3[1]];
});
var $Elm$Kernel$Random$list = F2(function (n, g) {
    return _Random_gen(function (seed) {
        // elm's listHelp prepends each value, so the result is in reverse
        // generation order — match it (matters for reproducible fuzz inputs).
        var out = [];
        for (var i = 0; i < n; i++) {
            var r = g.gen(seed);
            out.unshift(r[0]);
            seed = r[1];
        }
        return [_List_fromArray(out), seed];
    });
});
var $Elm$Kernel$Random$step = F2(function (g, seed) {
    var r = g.gen(seed);
    return { $: '#2', a: r[0], b: r[1] };
});

// ELM.KERNEL.PARSER — the primitives behind elm/parser, ported from
// its kernel JavaScript so the package compiles from source.

var $Elm$Kernel$Parser$isSubString = F5(function (smallString, offset, row, col, bigString) {
    var smallLength = smallString.length;
    var isGood = offset + smallLength <= bigString.length;
    for (var i = 0; isGood && i < smallLength;) {
        var code = bigString.charCodeAt(offset);
        isGood = smallString[i++] === bigString[offset++]
            && (code === 0x000A
                ? (row++, col = 1, true)
                : (col++, (code & 0xF800) === 0xD800 ? smallString[i++] === bigString[offset++] : true));
    }
    return { $: '#3', a: isGood ? offset : -1, b: row, c: col };
});
var $Elm$Kernel$Parser$isSubChar = F3(function (predicate, offset, string) {
    // The predicate is `Char -> Bool`, so hand it a boxed char (dev-build Char rep).
    return string.length <= offset
        ? -1
        : (string.charCodeAt(offset) & 0xF800) === 0xD800
            ? (predicate(_Utils_chr(string.substr(offset, 2))) ? offset + 2 : -1)
            : (predicate(_Utils_chr(string[offset]))
                ? (string[offset] === '\n' ? -2 : offset + 1)
                : -1);
});
var $Elm$Kernel$Parser$isAsciiCode = F3(function (code, offset, string) {
    return string.charCodeAt(offset) === code;
});
var $Elm$Kernel$Parser$chompBase10 = F2(function (offset, string) {
    for (; offset < string.length; offset++) {
        var code = string.charCodeAt(offset);
        if (code < 0x30 || 0x39 < code) { return offset; }
    }
    return offset;
});
var $Elm$Kernel$Parser$consumeBase = F3(function (base, offset, string) {
    for (var total = 0; offset < string.length; offset++) {
        var digit = string.charCodeAt(offset) - 0x30;
        if (digit < 0 || base <= digit) { break; }
        total = base * total + digit;
    }
    return { $: '#2', a: offset, b: total };
});
var $Elm$Kernel$Parser$consumeBase16 = F2(function (offset, string) {
    for (var total = 0; offset < string.length; offset++) {
        var code = string.charCodeAt(offset);
        if (0x30 <= code && code <= 0x39) {
            total = 16 * total + code - 0x30;
        } else if (0x41 <= code && code <= 0x46) {
            total = 16 * total + code - 55;
        } else if (0x61 <= code && code <= 0x66) {
            total = 16 * total + code - 87;
        } else {
            break;
        }
    }
    return { $: '#2', a: offset, b: total };
});
var $Elm$Kernel$Parser$findSubString = F5(function (smallString, offset, row, col, bigString) {
    var newOffset = bigString.indexOf(smallString, offset);
    var target = newOffset < 0 ? bigString.length : newOffset + smallString.length;
    while (offset < target) {
        var code = bigString.charCodeAt(offset++);
        code === 0x000A
            ? (col = 1, row++)
            : (col++, (code & 0xF800) === 0xD800 && offset++);
    }
    return { $: '#3', a: newOffset, b: row, c: col };
});

// COMMANDS AND SUBSCRIPTIONS

var $Platform$Cmd$none = { $: 'CmdNone' };
var $Platform$Cmd$batch = function (cmds) { return { $: 'CmdBatch', cmds: _List_toArray(cmds) }; };
var $Platform$Cmd$map = F2(function (f, cmd) { return { $: 'CmdMap', f: f, cmd: cmd }; });
var $Platform$Sub$none = { $: 'SubNone' };
var $Platform$Sub$batch = function (subs) { return { $: 'SubBatch', subs: _List_toArray(subs) }; };
var $Platform$Sub$map = F2(function (f, sub) { return { $: 'SubMap', f: f, sub: sub }; });

// PORTS

var _Platform_portDefs = {};
function _Port_id(v) { return v; }
function _Platform_outgoingPort(name, converter) {
    _Platform_portDefs[name] = { direction: 'outgoing', subscribers: [] };
    return function (payload) {
        return { $: 'CmdPort', name: name, value: converter(payload) };
    };
}
function _Platform_incomingPort(name, converter) {
    _Platform_portDefs[name] = { direction: 'incoming', converter: converter };
    return function (toMsg) {
        return { $: 'SubPort', name: name, toMsg: toMsg, converter: converter };
    };
}

// EFFECT MANAGERS
//
// A port of elm's `_Platform` effect-manager protocol onto alm's CPS `_Task`
// model. `command`/`subscription` produce `Leaf` bags tagged with a manager
// `home`; each `effect module` registers a manager here. At program start each
// manager becomes a long-lived "process" with private state and a mailbox.
// Every update we gather the manager's Cmd/Sub leaves and deliver them to its
// `onEffects`; `sendToSelf` posts to its own mailbox, `sendToApp` feeds the app.
// alm's own effects (Http/Time/ports/...) stay concrete and never come here.

var _Platform_effectManagers = {};

// A module's `command` / `subscription`. The generated code hands it the
// manager's registration besides, which it has no use for: naming it is what
// keeps the registration in a bundle that has the leaf.
function _Platform_leaf(home) {
    return function (value) { return { $: 'Leaf', home: home, value: value }; };
}

function _Platform_createManager(init, onEffects, onSelfMsg, cmdMap, subMap) {
    return { init: init, onEffects: onEffects, onSelfMsg: onSelfMsg, cmdMap: cmdMap, subMap: subMap };
}

// Walk a Cmd/Sub bag, applying accumulated taggers through each manager's
// cmdMap/subMap, and bucket the resulting effects by manager home. Concrete
// alm effects (any tag other than the batch/map/leaf shapes) are ignored here —
// the runtime dispatch loop executes those directly.
function _Platform_toEffect(map, taggers, value) {
    return A2(map, function (x) {
        for (var t = taggers; t; t = t.rest) { x = t.tagger(x); }
        return x;
    }, value);
}

function _Platform_gatherEffects(isCmd, bag, taggers, dict) {
    if (!bag) { return; }
    switch (bag.$) {
        case 'CmdNone': case 'SubNone': return;
        case 'CmdBatch':
            bag.cmds.forEach(function (b) { _Platform_gatherEffects(isCmd, b, taggers, dict); });
            return;
        case 'SubBatch':
            bag.subs.forEach(function (b) { _Platform_gatherEffects(isCmd, b, taggers, dict); });
            return;
        case 'CmdMap':
            _Platform_gatherEffects(isCmd, bag.cmd, { tagger: bag.f, rest: taggers }, dict);
            return;
        case 'SubMap':
            _Platform_gatherEffects(isCmd, bag.sub, { tagger: bag.f, rest: taggers }, dict);
            return;
        case 'Leaf': {
            var mgr = _Platform_effectManagers[bag.home];
            var effect = _Platform_toEffect(isCmd ? mgr.cmdMap : mgr.subMap, taggers, bag.value);
            var slot = dict[bag.home] || (dict[bag.home] = { cmds: [], subs: [] });
            (isCmd ? slot.cmds : slot.subs).push(effect);
            return;
        }
        default: return;
    }
}

// A manager process: init runs once to produce initial state; messages
// (`fx` batches from the app, or `self` messages from sendToSelf) are handled
// one at a time, each producing the next state via a CPS task.
function _Platform_instantiateManager(home, sendToApp) {
    var info = _Platform_effectManagers[home];
    var proc = { mailbox: [], state: undefined, ready: false, running: false, info: info };
    proc.router = { sendToApp: sendToApp, proc: proc };
    _Task_fork(info.init, function (initialState) {
        proc.state = initialState;
        proc.ready = true;
        _Platform_stepManager(proc);
    }, function () {});
    return proc;
}

function _Platform_stepManager(proc) {
    if (proc.running || !proc.ready || proc.mailbox.length === 0) { return; }
    proc.running = true;
    var msg = proc.mailbox.shift();
    var info = proc.info;
    var task;
    if (msg.type === 'self') {
        task = A3(info.onSelfMsg, proc.router, msg.value, proc.state);
    } else {
        task = (info.cmdMap && info.subMap)
            ? A4(info.onEffects, proc.router, msg.cmds, msg.subs, proc.state)
            : A3(info.onEffects, proc.router, info.cmdMap ? msg.cmds : msg.subs, proc.state);
    }
    _Task_fork(task, function (newState) {
        proc.state = newState;
        proc.running = false;
        _Platform_stepManager(proc);
    }, function () {
        proc.running = false;
        _Platform_stepManager(proc);
    });
}

function _Platform_sendToManager(proc, msg) {
    proc.mailbox.push(msg);
    _Platform_stepManager(proc);
}

var $Platform$sendToApp = F2(function (router, msg) {
    return _Task(function (ok) {
        router.sendToApp(msg);
        ok(_Utils_Tuple0);
    });
});

var $Platform$sendToSelf = F2(function (router, msg) {
    return _Task(function (ok) {
        _Platform_sendToManager(router.proc, { type: 'self', value: msg });
        ok(_Utils_Tuple0);
    });
});

// Process: background tasks for effect managers. Spawning captures any canceller
// the task's binding returns (e.g. Time's setInterval → clearInterval, Http's
// request → abort); `kill` invokes it. Tasks that carry no canceller simply run
// to completion, and killing them is a no-op — enough for fire-and-forget loops.
var $Process$spawn = function (task) {
    return _Task(function (ok) {
        var cancel = _Task_fork(task, function () {}, function () {});
        ok({ $: 'ProcessId', cancel: typeof cancel === 'function' ? cancel : null });
    });
};
var $Process$kill = function (id) {
    return _Task(function (ok) {
        if (id && id.cancel) { id.cancel(); }
        ok(_Utils_Tuple0);
    });
};

// PROGRAMS

var $Browser$sandbox = function (impl) {
    return { $: 'Program', kind: 'sandbox', impl: impl };
};
var $Browser$element = function (impl) {
    return { $: 'Program', kind: 'element', impl: impl };
};
var $Browser$document = function (impl) {
    return { $: 'Program', kind: 'document', impl: impl };
};
var $Browser$application = function (impl) {
    return { $: 'Program', kind: 'application', impl: impl };
};
var $Platform$worker = function (impl) {
    return { $: 'Program', kind: 'worker', impl: impl };
};

var $Browser$Navigation$pushUrl = F2(function (_key, url) {
    return { $: 'CmdNav', kind: 'push', url: url };
});
var $Browser$Navigation$replaceUrl = F2(function (_key, url) {
    return { $: 'CmdNav', kind: 'replace', url: url };
});
var $Browser$Navigation$back = F2(function (_key, n) {
    return { $: 'CmdNav', kind: 'go', n: -n };
});
var $Browser$Navigation$forward = F2(function (_key, n) {
    return { $: 'CmdNav', kind: 'go', n: n };
});

function _Browser_currentUrl() {
    var parsed = $Url$fromString(typeof location !== 'undefined' ? location.href : 'http://localhost/');
    return parsed.$ === 'Just' ? parsed.a : {
        protocol: { $: 'Http' }, host: 'localhost', port_: $Maybe$Nothing,
        path: '/', query: $Maybe$Nothing, fragment: $Maybe$Nothing
    };
}

// Run `fn` after the current synchronous frame. Elm defers a program's
// initial Cmd this way so that ports subscribed right after `init()` returns
// (the `app.ports.x.subscribe(...)` line) are registered before the Cmd fires.
function _Platform_defer(fn) {
    if (typeof queueMicrotask === 'function') { queueMicrotask(fn); }
    else { Promise.resolve().then(fn); }
}

function _Platform_wrap(value) {
    if (!value || value.$ !== 'Program') { return value; }
    return {
        init: function (opts) {
            return _Platform_initialize(value, opts || {});
        }
    };
}

// The entry module's public object. elm puts the program's initializer
// directly on it (`Elm.Main.init(...)`); alm has `main` itself there besides,
// which need not be a program.
function _Platform_module(exports, main) {
    if (main && main.$ === 'Program') { exports.init = _Platform_wrap(main).init; }
    return exports;
}

// Publish the bundle as `Elm` in whatever scope loaded it — `module.exports`
// under CommonJS, the global object in a browser. Two bundles loaded into one
// scope merge, so several `alm make` outputs can share a page.
function _Platform_export(scope, exports) {
    // Programs record themselves for `alm make --live` as they start; this is
    // what lets the reload shim find one whoever called `init`.
    for (var name in exports) { _Platform_registerHot(exports[name], name); }
    if (scope.Elm) {
        for (var name in exports) { scope.Elm[name] = exports[name]; }
    } else {
        scope.Elm = exports;
    }
}

// The module name is known only here, and the shim needs it to find a program's
// replacement in a new build — so `init` is wrapped to record it. The options go
// with it: an embedded program is usually started with `flags`, and a swap that
// re-initialized without them would fail the flags decoder on the first save.
//
// The registry is looked up when `init` runs rather than now, so that installing
// it does not have to precede the bundle. Nothing may be prepended to a bundle
// that has a source map: the map addresses generated *lines*, and every line
// added at the top puts every mapping one line out.
function _Platform_registerHot(module, name) {
    if (!module || typeof module.init !== 'function' || module.__alm_hot) { return; }
    var init = module.init;
    module.__alm_hot = true;
    module.init = function (opts) {
        var app = init(opts);
        var hot = typeof window !== 'undefined' && window.__alm_hot__;
        if (hot) { hot.apps.push({ module: name, app: app, opts: opts || {} }); }
        return app;
    };
}

// A program with the decoder for its flags (`main`'s type says what they are).
function _Platform_flags(program, decoder) {
    if (program && program.$ === 'Program') { program.flags = decoder; }
    return program;
}

// What `init` is handed: the flags the program was started with, decoded.
// Flags of another shape stop the program here, with elm's words for it.
function _Platform_decodeFlags(program, flags) {
    if (!program.flags) { return flags; }
    var result = program.flags.run(flags === undefined ? null : flags);
    if (!result.ok) {
        throw new Error('Problem with the flags given to your Elm program on initialization.\n\n' + $Json$Decode$errorToString(result.error));
    }
    return result.value;
}

function _Platform_initialize(program, opts) {
    var impl = program.impl;
    var doc = (opts.node && opts.node.ownerDocument) ||
        (typeof document !== 'undefined' ? document : null);
    var isSandbox = program.kind === 'sandbox';
    var isDocument = program.kind === 'document' || program.kind === 'application';

    var model;
    var initialCmd = null;
    // A hot swap hands the running model back in. `init` is skipped entirely:
    // re-running it would redo whatever the program does on startup, and its
    // initial Cmd would fire a second time.
    if (opts && opts.__alm_model !== undefined) {
        model = opts.__alm_model;
    } else if (isSandbox) {
        model = impl.init;
    } else if (program.kind === 'application') {
        var key = { $: 'Key' };
        var triple = A3(impl.init, _Platform_decodeFlags(program, opts.flags), _Browser_currentUrl(), key);
        model = triple.a;
        initialCmd = triple.b;
    } else {
        var pair = impl.init(_Platform_decodeFlags(program, opts.flags));
        model = pair.a;
        initialCmd = pair.b;
    }

    var lastTitle = null;
    function view(m) {
        if (!isDocument) { return impl.view(m); }
        var docView = impl.view(m);
        if (doc && docView.title !== lastTitle) {
            lastTitle = docView.title;
            doc.title = docView.title;
        }
        return {
            $: 'VNode', tag: 'div', attrs: [],
            kids: _List_toArray(docView.body)
        };
    }
    if (!impl.view) { view = null; }

    var vnode = null;
    var root = null;

    // Live subscription state.
    var activePortSubs = {};   // port name -> [handler]
    var activeDomSubs = [];    // { name, handler } attached to document
    var animationFrame = null;

    function dispatch(msg) {
        if (isSandbox) {
            model = A2(impl.update, msg, model);
        } else {
            var next = A2(impl.update, msg, model);
            model = next.a;
            runCmd(next.b, function (m) { return m; });
            enqueueManagerEffects(next.b);
        }
        if (view) {
            var newVnode = view(model);
            root = _VDom_patch(root, vnode, newVnode, dispatch, doc);
            vnode = newVnode;
        }
        updateSubs();
    }

    // Effect-manager processes for this program instance (empty for the common
    // case of no `effect module`s). Manager definitions are global; each program
    // gets its own processes so two mounted programs do not share state.
    var managerHomes = Object.keys(_Platform_effectManagers);
    var managerProcs = {};
    for (var _mi = 0; _mi < managerHomes.length; _mi++) {
        managerProcs[managerHomes[_mi]] = _Platform_instantiateManager(managerHomes[_mi], dispatch);
    }
    function enqueueManagerEffects(cmdBag) {
        if (managerHomes.length === 0) { return; }
        var subBag = (!isSandbox && impl.subscriptions) ? impl.subscriptions(model) : null;
        var dict = {};
        _Platform_gatherEffects(true, cmdBag, null, dict);
        _Platform_gatherEffects(false, subBag, null, dict);
        for (var i = 0; i < managerHomes.length; i++) {
            var home = managerHomes[i];
            var fx = dict[home] || { cmds: [], subs: [] };
            _Platform_sendToManager(managerProcs[home], {
                type: 'fx',
                cmds: _List_fromArray(fx.cmds),
                subs: _List_fromArray(fx.subs)
            });
        }
    }

    function runCmd(cmd, tagger) {
        if (!cmd) { return; }
        switch (cmd.$) {
            case 'CmdNone': return;
            case 'CmdBatch': cmd.cmds.forEach(function (c) { runCmd(c, tagger); }); return;
            case 'CmdMap': {
                var f = cmd.f;
                runCmd(cmd.cmd, function (m) { return tagger(f(m)); });
                return;
            }
            case 'CmdPort': {
                var def = _Platform_portDefs[cmd.name];
                if (def) {
                    def.subscribers.slice().forEach(function (fn) { fn(cmd.value); });
                }
                return;
            }
            case 'CmdWrite':
                console.log(cmd.s);
                return;
            case 'CmdTask':
                _Task_fork(cmd.task,
                    function (msg) { dispatch(tagger(msg)); },
                    function (x) {
                        throw new Error('Task failed without an error handler: ' + _Debug_toString(x));
                    }
                );
                return;
            case 'CmdLoad':
                if (typeof window !== 'undefined') { window.location.href = cmd.url; }
                return;
            case 'CmdReload':
                if (typeof window !== 'undefined') { window.location.reload(); }
                return;
            case 'CmdNav': {
                if (typeof history === 'undefined') { return; }
                if (cmd.kind === 'push') {
                    history.pushState({}, '', cmd.url);
                    dispatch(impl.onUrlChange(_Browser_currentUrl()));
                } else if (cmd.kind === 'replace') {
                    history.replaceState({}, '', cmd.url);
                    dispatch(impl.onUrlChange(_Browser_currentUrl()));
                } else {
                    history.go(cmd.n); // popstate will fire onUrlChange
                }
                return;
            }
        }
    }

    function collectSubs(sub, tagger, acc) {
        if (!sub) { return; }
        switch (sub.$) {
            case 'SubNone': return;
            case 'SubBatch': sub.subs.forEach(function (s) { collectSubs(s, tagger, acc); }); return;
            case 'SubMap': {
                var f = sub.f;
                collectSubs(sub.sub, function (m) { return tagger(f(m)); }, acc);
                return;
            }
            case 'SubPort': {
                (acc.ports[sub.name] = acc.ports[sub.name] || []).push(function (jsValue) {
                    dispatch(tagger(sub.toMsg(sub.converter(jsValue))));
                });
                return;
            }
            case 'SubDom':
                acc.dom.push({ name: sub.name, decoder: sub.decoder, tagger: tagger });
                return;
            case 'SubAnimation':
                acc.animation.push({ toMsg: sub.toMsg, delta: sub.delta, tagger: tagger });
                return;
        }
    }

    function updateSubs() {
        var acc = { ports: {}, dom: [], animation: [] };
        if (!isSandbox && impl.subscriptions) {
            collectSubs(impl.subscriptions(model), function (m) { return m; }, acc);
        }
        activePortSubs = acc.ports;

        // Document-level DOM listeners: drop and re-add (simple and correct).
        if (doc && doc.addEventListener) {
            activeDomSubs.forEach(function (record) {
                doc.removeEventListener(record.name, record.handler);
            });
            activeDomSubs = acc.dom.map(function (spec) {
                var handler = function (e) {
                    var r = spec.decoder.run(e);
                    if (r.ok) { dispatch(spec.tagger(r.value)); }
                };
                doc.addEventListener(spec.name, handler);
                return { name: spec.name, handler: handler };
            });
        }

        // Time subscriptions are handled by the Time effect manager (see the
        // bundled Time effect module), not here.

        // Animation frames.
        if (animationFrame) {
            (typeof cancelAnimationFrame !== 'undefined' ? cancelAnimationFrame : clearTimeout)(animationFrame.id);
            animationFrame = null;
        }
        if (acc.animation.length > 0) {
            var raf = typeof requestAnimationFrame !== 'undefined'
                ? requestAnimationFrame
                : function (fn) { return setTimeout(function () { fn(Date.now()); }, 16); };
            var last = Date.now();
            var loop = function () {
                var now = Date.now();
                var delta = now - last;
                last = now;
                acc.animation.forEach(function (spec) {
                    dispatch(spec.tagger(spec.toMsg(spec.delta ? delta : _Time_posix(now))));
                });
                if (animationFrame) { animationFrame.id = raf(loop); }
            };
            animationFrame = { id: raf(loop) };
        }
    }

    if (view) {
        vnode = view(model);
        root = _VDom_render(vnode, dispatch, doc);
        if (isDocument) {
            // Browser.document/application own the page: mount a root
            // container into <body>.
            doc.body.appendChild(root);
        } else if (opts.node) {
            if (opts.node.parentNode) {
                opts.node.parentNode.replaceChild(root, opts.node);
            } else {
                opts.node.appendChild(root);
            }
        } else {
            throw new Error('This program needs a DOM node: Elm.Main.init({ node: ... })');
        }
    }

    if (program.kind === 'application' && doc && doc.addEventListener) {
        // Intercept plain left-clicks on same-origin links.
        doc.addEventListener('click', function (e) {
            if (e.defaultPrevented || e.button !== 0 || e.ctrlKey || e.metaKey || e.shiftKey) {
                return;
            }
            var t = e.target;
            while (t && t.tagName !== 'A') { t = t.parentNode; }
            if (!t || !t.href || t.hasAttribute('download') || t.getAttribute('target')) {
                return;
            }
            e.preventDefault();
            var parsed = $Url$fromString(t.href);
            var sameOrigin = typeof location !== 'undefined' &&
                t.href.indexOf(location.origin + '/') === 0;
            dispatch(impl.onUrlRequest(
                sameOrigin && parsed.$ === 'Just'
                    ? { $: 'Internal', a: parsed.a }
                    : { $: 'External', a: t.href }
            ));
        });
        if (typeof window !== 'undefined') {
            window.addEventListener('popstate', function () {
                dispatch(impl.onUrlChange(_Browser_currentUrl()));
            });
        }
    }

    updateSubs();
    // Defer the initial Cmd so a port subscriber attached synchronously after
    // `init()` returns receives values the Cmd sends (matching Elm).
    if (initialCmd) {
        _Platform_defer(function () { runCmd(initialCmd, function (m) { return m; }); });
    }
    // Deliver the initial batch of manager effects (initial Cmd + subscriptions),
    // deferred like the initial Cmd so port subscribers attached right after
    // `init()` returns are in place before a manager can call back into the app.
    if (managerHomes.length > 0) {
        _Platform_defer(function () { enqueueManagerEffects(initialCmd); });
    }

    // The app.ports API.
    var ports = {};
    Object.keys(_Platform_portDefs).forEach(function (name) {
        var def = _Platform_portDefs[name];
        if (def.direction === 'outgoing') {
            ports[name] = {
                subscribe: function (fn) { def.subscribers.push(fn); },
                unsubscribe: function (fn) {
                    var i = def.subscribers.indexOf(fn);
                    if (i > -1) { def.subscribers.splice(i, 1); }
                }
            };
        } else {
            ports[name] = {
                send: function (value) {
                    (activePortSubs[name] || []).slice().forEach(function (fn) { fn(value); });
                }
            };
        }
    });

    // Hooks the live-reload shim uses to swap this program for a new build.
    // Detaching the document-level listeners and stopping the scheduled work
    // is what keeps a swapped-out program from going on reacting to events
    // behind its replacement.
    function teardown() {
        for (var i = 0; i < activeDomSubs.length; i++) {
            var sub = activeDomSubs[i];
            if (doc) { doc.removeEventListener(sub.name, sub.handler); }
        }
        activeDomSubs = [];
        activePortSubs = {};
        if (animationFrame !== null) {
            if (typeof cancelAnimationFrame === 'function') {
                cancelAnimationFrame(animationFrame);
            }
            animationFrame = null;
        }
        // An effect manager owns real resources (Time's intervals, Http's
        // in-flight requests). Handing it an empty effect set is how it is
        // told to let them go — the same message it gets when the last
        // subscription disappears. Its route back into the app is cut too, so
        // anything already in flight cannot reach the program being replaced.
        for (var h = 0; h < managerHomes.length; h++) {
            var proc = managerProcs[managerHomes[h]];
            if (!proc) { continue; }
            _Platform_sendToManager(proc, {
                type: 'fx', cmds: _List_fromArray([]), subs: _List_fromArray([])
            });
            proc.router.sendToApp = function () {};
        }
        managerProcs = {};
    }

    return {
        ports: ports,
        __alm_model: function () { return model; },
        // Mounting *replaces* `opts.node` with the rendered root, so the node
        // the caller passed in is detached the moment the program starts. A
        // swap has to be told where the program actually lives.
        __alm_root: function () { return root; },
        __alm_kind: program.kind,
        __alm_teardown: teardown
    };
}
