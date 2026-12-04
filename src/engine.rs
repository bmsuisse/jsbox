//! Python-free pieces shared by the native Rust API (`runtime.rs`) and the
//! PyO3 bindings (`python.rs`): JS prelude scripts, module loaders, guards.
use rquickjs::context::EvalOptions;
use rquickjs::convert::Coerced;
use rquickjs::loader::{ImportAttributes, Loader, Resolver};
use rquickjs::module::Declared;
use rquickjs::{qjs, CaughtError, CatchResultExt, Ctx, Exception, Function, Module, TypedArray, Value, Type};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

pub(crate) const MAX_DEPTH: usize = 64;
pub(crate) const MAX_SAFE: f64 = 9007199254740992.0;
pub(crate) const DEFAULT_MEMORY: usize = 64 * 1024 * 1024;
pub(crate) const DEFAULT_STACK: usize = 1024 * 1024;
pub(crate) const DEFAULT_VALUE_BYTES: usize = 16 * 1024 * 1024;
/// Each converted node costs at least this much, so huge arrays of tiny
/// values are bounded too, not just big strings.
pub(crate) const NODE_COST: usize = 16;

pub(crate) type Modules = Rc<RefCell<HashMap<String, String>>>;

pub(crate) struct StaticResolver(pub(crate) Modules);
pub(crate) struct StaticLoader(pub(crate) Modules);

impl Resolver for StaticResolver {
    fn resolve<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        _base: &str,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<String> {
        if self.0.borrow().contains_key(name) {
            Ok(name.to_string())
        } else {
            Err(Exception::throw_message(ctx, &format!("module not found: {name}")))
        }
    }
}

impl Loader for StaticLoader {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<Module<'js, Declared>> {
        let src = self.0.borrow().get(name).cloned();
        match src {
            Some(s) => Module::declare(ctx.clone(), name, s),
            None => Err(Exception::throw_message(ctx, &format!("module not found: {name}"))),
        }
    }
}

/// `check_syntax(module=True)` only parses: every import resolves to an empty stub module.
pub(crate) struct StubResolver;
pub(crate) struct StubLoader;

impl Resolver for StubResolver {
    fn resolve<'js>(&mut self, _: &Ctx<'js>, _: &str, name: &str, _: Option<ImportAttributes<'js>>) -> rquickjs::Result<String> {
        Ok(name.to_string())
    }
}

impl Loader for StubLoader {
    fn load<'js>(&mut self, ctx: &Ctx<'js>, name: &str, _: Option<ImportAttributes<'js>>) -> rquickjs::Result<Module<'js, Declared>> {
        Module::declare(ctx.clone(), name, "")
    }
}

/// Native builtins are not interruptible, and a few have no bound: `Array(2**32-1).sort()` or
/// `BigInt('9'.repeat(200000))` hold the host thread for minutes regardless of `timeout=`. These
/// wrappers refuse the degenerate sizes up front (arrays past 2**26 elements are far beyond the
/// default heap anyway; BigInt parsing is quadratic). Best effort, not a boundary: an array-like
/// with a getter for `length` can still slip through; use `run_killable` for untrusted code.
pub(crate) const NATIVE_GUARDS_JS: &str = r#"(function () {
  const MAX_ARRAY = 2 ** 26, MAX_DIGITS = 32768;
  const def = (o, k, v) => Object.defineProperty(o, k, { value: v, writable: true, configurable: true, enumerable: false });
  const apply = Reflect.apply;
  for (const name of ['sort', 'reverse', 'join', 'copyWithin', 'fill', 'toSorted', 'toReversed', 'toSpliced', 'flat', 'flatMap']) {
    const orig = Array.prototype[name];
    if (typeof orig !== 'function') continue;
    const w = { [name](...args) {
      if (this != null && this.length > MAX_ARRAY) throw new RangeError('array too large for Array.prototype.' + name);
      return apply(orig, this, args);
    } }[name];
    def(w, 'length', orig.length);
    def(Array.prototype, name, w);
  }
  const B = BigInt;
  const NB = function BigInt(v) {
    if (new.target) throw new TypeError('BigInt is not a constructor');
    if (typeof v === 'object' && v !== null) v = String(v); // coerce first, so an object cannot smuggle a long string past the check
    if (typeof v === 'string' && v.length > MAX_DIGITS) throw new RangeError('BigInt string too long');
    return B(v);
  };
  NB.prototype = B.prototype;
  def(NB, 'asIntN', B.asIntN); def(NB, 'asUintN', B.asUintN);
  def(B.prototype, 'constructor', NB);
  def(globalThis, 'BigInt', NB);
})()"#;

/// Largest accepted `max_stack_size`: the native stack of a worker thread is the real limit,
/// and QuickJS segfaults the host if its own limit lies beyond it.
pub(crate) const MAX_STACK_LIMIT: usize = 4 * 1024 * 1024;

/// Marks a Runtime as running; dropped on every exit path.
pub(crate) struct BusyGuard<'a>(pub(crate) &'a Cell<bool>);

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

/// JS that rewrites `Set`/`Map`/`Date` inside a result to arrays/objects/ISO strings.
/// It captures the intrinsics at start-up, so a guest that overwrites `Set` or
/// `Object` cannot change how its own result is read.
pub(crate) const PLAIN_JS: &str = r#"(function () {
  const S = Set, M = Map, D = Date, isArr = Array.isArray, keys = Object.keys, getProto = Object.getPrototypeOf;
  const OP = Object.prototype, isView = ArrayBuffer.isView, sHas = S.prototype.has, mHas = M.prototype.has;
  const sVals = S.prototype.values, mEnt = M.prototype.entries, iso = D.prototype.toISOString, time = D.prototype.getTime;
  const from = Array.from, call = Function.prototype.call.bind(Function.prototype.call);
  const brand = (fn, x) => { try { call(fn, x, 0); return true; } catch (_e) { return false; } };
  const seen = new WeakSet();
  function plain(x, d) {
    if (x === null || typeof x !== 'object' || d > 64 || isView(x) || seen.has(x)) return x;
    seen.add(x);
    try {
      if (isArr(x)) { const out = new Array(x.length); for (let i = 0; i < x.length; i++) out[i] = plain(x[i], d + 1); return out; }
      const proto = getProto(x);
      if (proto !== OP && proto !== null) {
        if (brand(sHas, x)) return from(call(sVals, x), (e) => plain(e, d + 1));
        if (brand(mHas, x)) { const out = {}; for (const [k, v] of call(mEnt, x)) out[String(k)] = plain(v, d + 1); return out; }
        try { const t = call(time, x); return t === t ? call(iso, x) : null; } catch (_e) { /* not a Date */ }
        return x;
      }
      const out = {}; for (const k of keys(x)) out[k] = plain(x[k], d + 1); return out;
    } finally { seen.delete(x); }
  }
  return (x) => plain(x, 0);
})()"#;

pub(crate) struct Plain<'js>(pub(crate) Function<'js>);

// SAFETY: `Plain` only holds a `Function<'js>`, which is itself covariant in `'js` the way rquickjs requires.
unsafe impl<'js> rquickjs::JsLifetime<'js> for Plain<'js> {
    type Changed<'to> = Plain<'to>;
}

/// Native TextEncoder/TextDecoder/btoa/atob: libraries (JSZip, pptxgenjs, vega)
/// lean on them, and the pure-JS shims are the slowest part of a QuickJS run.
pub(crate) const WEB_BYTES_JS: &str = r#"(function (enc, dec, b2a, a2b) {
  class TextEncoder { get encoding() { return 'utf-8'; } encode(s = '') { return enc(String(s)); } }
  class TextDecoder {
    constructor(label = 'utf-8') {
      const l = String(label).toLowerCase();
      if (l !== 'utf-8' && l !== 'utf8') throw new RangeError('only utf-8 is supported');
    }
    get encoding() { return 'utf-8'; }
    decode(input) {
      if (input === undefined) return '';
      const b = ArrayBuffer.isView(input) ? new Uint8Array(input.buffer, input.byteOffset, input.byteLength) : new Uint8Array(input);
      return dec(b);
    }
  }
  const def = (k, v) => Object.defineProperty(globalThis, k, { value: v, writable: true, configurable: true, enumerable: false });
  def('TextEncoder', TextEncoder); def('TextDecoder', TextDecoder);
  def('btoa', (s) => b2a(String(s))); def('atob', (s) => a2b(String(s)));
})"#;

pub(crate) fn install_web_bytes<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<()> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let enc = Function::new(ctx.clone(), |ctx: Ctx<'js>, s: rquickjs::String<'js>| -> rquickjs::Result<TypedArray<'js, u8>> {
        TypedArray::new(ctx, s.to_string()?.into_bytes())
    })?;
    let dec = Function::new(ctx.clone(), |ctx: Ctx<'js>, b: TypedArray<'js, u8>| -> rquickjs::Result<rquickjs::String<'js>> {
        let bytes = unsafe { b.as_bytes() }.unwrap_or_default();
        let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
        rquickjs::String::from_str(ctx, &String::from_utf8_lossy(bytes))
    })?;
    let b2a = Function::new(ctx.clone(), |ctx: Ctx<'js>, s: rquickjs::String<'js>| -> rquickjs::Result<String> {
        let mut raw = Vec::new();
        for c in s.to_string()?.chars() {
            match u8::try_from(u32::from(c)) {
                Ok(b) => raw.push(b),
                Err(_) => return Err(Exception::throw_message(&ctx, "InvalidCharacterError: string contains characters outside Latin1")),
            }
        }
        Ok(STANDARD.encode(raw))
    })?;
    let a2b = Function::new(ctx.clone(), |ctx: Ctx<'js>, s: rquickjs::String<'js>| -> rquickjs::Result<rquickjs::String<'js>> {
        let clean: String = s.to_string()?.chars().filter(|c| !c.is_ascii_whitespace()).collect();
        let clean = clean.trim_end_matches('=');
        let raw = base64::engine::general_purpose::STANDARD_NO_PAD
            .decode(clean)
            .map_err(|_| Exception::throw_message(&ctx, "InvalidCharacterError: invalid base64"))?;
        let latin1: String = raw.iter().map(|&b| char::from(b)).collect();
        rquickjs::String::from_str(ctx, &latin1)
    })?;
    let install: Function = ctx.eval(WEB_BYTES_JS)?;
    install.call::<_, ()>((enc, dec, b2a, a2b))
}

pub(crate) const CONSOLE_LEVELS: [&str; 8] = ["log", "info", "debug", "dir", "table", "warn", "error", "trace"];

/// Text for a thrown non-Error value. Primitives only: no guest code runs and no heap address leaks.
pub(crate) fn describe_thrown(v: &Value<'_>) -> String {
    match v.type_of() {
        Type::String | Type::Int | Type::Float | Type::Bool | Type::BigInt => {
            v.get::<Coerced<String>>().map(|s| s.0).unwrap_or_default()
        }
        Type::Null => "null".into(),
        Type::Undefined | Type::Uninitialized => "undefined".into(),
        Type::Symbol => "Symbol()".into(),
        Type::Function | Type::Constructor => "[function]".into(),
        _ => "[object]".into(),
    }
}

/// Scripts run sloppy like a browser/V8 script; rquickjs defaults to strict.
pub(crate) fn eval_script<'js>(ctx: &Ctx<'js>, code: &str) -> Result<Value<'js>, CaughtError<'js>> {
    let mut o = EvalOptions::default();
    o.strict = false;
    ctx.eval_with_options::<Value, _>(code, o).catch(ctx)
}

/// Compile-only parse of `code` (script or module); never executes it.
pub(crate) fn compile_only<'js>(ctx: &Ctx<'js>, code: &str, module: bool) -> Result<(), CaughtError<'js>> {
    let kind = if module { qjs::JS_EVAL_TYPE_MODULE } else { qjs::JS_EVAL_TYPE_GLOBAL };
    let flags = (kind | qjs::JS_EVAL_FLAG_COMPILE_ONLY) as std::os::raw::c_int;
    // QuickJS reads one byte past `len` (the buffer must be NUL-terminated), and a Rust `&str`
    // is not: copy into a terminated buffer.
    let mut buf = Vec::with_capacity(code.len() + 1);
    buf.extend_from_slice(code.as_bytes());
    buf.push(0);
    // SAFETY: ctx is live; `buf` is NUL-terminated with `code.len()` payload bytes, the filename is
    // NUL-terminated; COMPILE_ONLY never executes the source, and the returned value is freed here.
    let r: rquickjs::Result<()> = unsafe {
        let raw = ctx.as_raw().as_ptr();
        let v = qjs::JS_Eval(raw, buf.as_ptr().cast(), code.len() as _, c"check".as_ptr(), flags);
        let failed = v.tag == qjs::JS_TAG_EXCEPTION as i64;
        qjs::JS_FreeValue(raw, v);
        if failed { Err(rquickjs::Error::Exception) } else { Ok(()) }
    };
    r.catch(ctx)
}
