//! Native (Python-free) Rust API over the QuickJS engine.
use crate::engine::*;
use crate::natives;
use rquickjs::convert::Coerced;
use rquickjs::prelude::Rest;
use rquickjs::{
    ArrayBuffer, Atom, CatchResultExt, CaughtError, Ctx, Exception, Function, Module, Object,
    Persistent, Type, TypedArray,
};
use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::Rc;
use std::time::{Duration, Instant};

/// A value crossing the Rust/JavaScript boundary (JSON-like, plus bytes and BigInt).
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    /// A JS `BigInt` beyond the i64 range, as decimal digits.
    BigInt(String),
    String(String),
    /// `Uint8Array` / `ArrayBuffer` contents.
    Bytes(Vec<u8>),
    Array(Vec<Value>),
    /// Insertion-ordered key/value pairs.
    Object(Vec<(String, Value)>),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    /// The script threw (or failed to compile).
    JavaScript { name: Option<String>, message: String, stack: String },
    /// The script exceeded its timeout.
    Timeout,
    /// A value could not be converted or exceeded `max_value_bytes`.
    Conversion(String),
    /// A host function returned `Err`; carries its message. The guest only sees
    /// a generic `host function failed` error.
    Host(String),
    /// Re-entrant call (eval from inside a host function).
    Busy,
    /// Engine setup or internal failure.
    Engine(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::JavaScript { message, stack, .. } if stack.is_empty() => write!(f, "{message}"),
            Error::JavaScript { message, stack, .. } => write!(f, "{message}\n{stack}"),
            Error::Timeout => f.write_str("script exceeded its timeout"),
            Error::Conversion(m) | Error::Engine(m) => f.write_str(m),
            Error::Host(m) => write!(f, "host function failed: {m}"),
            Error::Busy => f.write_str("Runtime is busy: re-entrant calls are not supported"),
        }
    }
}

impl std::error::Error for Error {}

fn eng(e: rquickjs::Error) -> Error {
    Error::Engine(e.to_string())
}

/// A host function callable from JS. Return `Err(message)` to throw in the guest.
pub type HostFn = dyn Fn(Vec<Value>) -> Result<Value, String>;
type ConsoleFn = dyn Fn(&str, &[Value]);

pub struct Options {
    /// Heap limit in bytes; 0 disables.
    pub memory_limit: usize,
    /// Native stack limit, 1..=4 MiB.
    pub max_stack_size: usize,
    /// Upper bound on the bytes copied across the boundary per conversion.
    pub max_value_bytes: usize,
    /// Unconvertible results (functions, symbols, cycles) become placeholder strings.
    pub lossy: bool,
    /// Install a Node-compatible `Buffer` global.
    pub buffer: bool,
    /// Receives `console.*` calls as `(level, args)`.
    pub on_console: Option<Box<ConsoleFn>>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            memory_limit: DEFAULT_MEMORY,
            max_stack_size: DEFAULT_STACK,
            max_value_bytes: DEFAULT_VALUE_BYTES,
            lossy: false,
            buffer: false,
            on_console: None,
        }
    }
}

struct Budget {
    left: Cell<usize>,
    lossy: bool,
}

impl Budget {
    fn new(max: usize, lossy: bool) -> Self {
        Self { left: Cell::new(max), lossy }
    }
    fn take(&self, n: usize) -> Result<(), Error> {
        let left = self.left.get();
        if n > left {
            return Err(Error::Conversion("value exceeds max_value_bytes".into()));
        }
        self.left.set(left - n);
        Ok(())
    }
}

fn to_js<'js>(ctx: &Ctx<'js>, v: &Value, depth: usize, b: &Budget) -> Result<rquickjs::Value<'js>, Error> {
    use rquickjs::Value as J;
    if depth > MAX_DEPTH {
        return Err(Error::Conversion("value nested too deeply".into()));
    }
    b.take(NODE_COST)?;
    Ok(match v {
        Value::Null => J::new_null(ctx.clone()),
        Value::Bool(x) => J::new_bool(ctx.clone(), *x),
        Value::Int(n) => {
            if (*n as f64).abs() < MAX_SAFE {
                J::new_number(ctx.clone(), *n as f64)
            } else {
                rquickjs::BigInt::from_i64(ctx.clone(), *n).map_err(eng)?.into_value()
            }
        }
        Value::Float(f) => J::new_number(ctx.clone(), *f),
        Value::BigInt(digits) => {
            b.take(digits.len())?;
            let big: rquickjs::Function = ctx.globals().get("BigInt").map_err(eng)?;
            big.call((digits.as_str(),)).map_err(|_| Error::Conversion("invalid BigInt digits".into()))?
        }
        Value::String(s) => {
            b.take(s.len())?;
            rquickjs::String::from_str(ctx.clone(), s).map_err(eng)?.into_value()
        }
        Value::Bytes(bytes) => {
            b.take(bytes.len())?;
            TypedArray::<u8>::new(ctx.clone(), bytes.clone()).map_err(eng)?.into_value()
        }
        Value::Array(items) => {
            let arr = rquickjs::Array::new(ctx.clone()).map_err(eng)?;
            for (i, item) in items.iter().enumerate() {
                arr.set(i, to_js(ctx, item, depth + 1, b)?).map_err(eng)?;
            }
            arr.into_value()
        }
        Value::Object(pairs) => {
            let obj = Object::new(ctx.clone()).map_err(eng)?;
            for (k, val) in pairs {
                b.take(k.len())?;
                let atom = Atom::from_str(ctx.clone(), k).map_err(eng)?;
                obj.set(atom, to_js(ctx, val, depth + 1, b)?).map_err(eng)?;
            }
            obj.into_value()
        }
    })
}

fn from_js<'js>(v: &rquickjs::Value<'js>, depth: usize, b: &Budget) -> Result<Value, Error> {
    if depth > MAX_DEPTH {
        if b.lossy {
            return Ok(Value::String("[Circular]".into()));
        }
        return Err(Error::Conversion("value nested too deeply (cycle?)".into()));
    }
    b.take(NODE_COST)?;
    Ok(match v.type_of() {
        Type::Undefined | Type::Null | Type::Uninitialized => Value::Null,
        Type::Bool => Value::Bool(v.as_bool().unwrap()),
        Type::Int => Value::Int(i64::from(v.as_int().unwrap())),
        Type::Float => {
            let f = v.as_float().unwrap();
            if f.fract() == 0.0 && f.abs() < MAX_SAFE { Value::Int(f as i64) } else { Value::Float(f) }
        }
        Type::BigInt => {
            let digits = v.get::<Coerced<String>>().map_err(eng)?.0;
            b.take(digits.len())?;
            match digits.parse::<i64>() {
                Ok(n) => Value::Int(n),
                Err(_) => Value::BigInt(digits),
            }
        }
        Type::String => {
            let s = v.as_string().unwrap().to_string().map_err(eng)?;
            b.take(s.len())?;
            Value::String(s)
        }
        Type::Array => {
            let len: f64 = v.as_object().unwrap().get("length").map_err(eng)?;
            if len >= f64::from(i32::MAX) {
                return Err(Error::Conversion("array too long to convert".into()));
            }
            let arr = v.as_array().unwrap();
            let mut out = Vec::new();
            for i in 0..len as usize {
                let item: rquickjs::Value = arr.get(i).map_err(eng)?;
                out.push(from_js(&item, depth + 1, b)?);
            }
            Value::Array(out)
        }
        Type::Object | Type::Exception => {
            let obj = v.as_object().unwrap();
            let bytes = TypedArray::<u8>::from_object(obj.clone())
                .ok()
                .and_then(|t| unsafe { t.as_bytes() }.map(<[u8]>::to_vec))
                .or_else(|| {
                    ArrayBuffer::from_object(obj.clone()).and_then(|a| unsafe { a.as_bytes() }.map(<[u8]>::to_vec))
                });
            if let Some(bytes) = bytes {
                b.take(bytes.len())?;
                return Ok(Value::Bytes(bytes));
            }
            let mut pairs = Vec::new();
            for kv in obj.props::<rquickjs::Value, rquickjs::Value>() {
                let (key, val) = kv.map_err(eng)?;
                let k = match key.as_string() {
                    Some(s) => s.to_string().map_err(eng)?,
                    None => key.get::<Coerced<String>>().map_err(eng)?.0,
                };
                if val.is_function() && !b.lossy {
                    continue;
                }
                b.take(k.len())?;
                pairs.push((k, from_js(&val, depth + 1, b)?));
            }
            Value::Object(pairs)
        }
        Type::Function | Type::Constructor if b.lossy => Value::String("[function]".into()),
        Type::Symbol if b.lossy => Value::String("[symbol]".into()),
        t if b.lossy => Value::String(format!("[{t:?}]")),
        t => return Err(Error::Conversion(format!("cannot convert JS {t:?} to a Rust value"))),
    })
}

type HostErr = Rc<RefCell<Option<(Persistent<rquickjs::Value<'static>>, String)>>>;

/// `Persistent` has no `Drop`; always restore (and drop) it inside the context.
fn clear_stash<'js>(ctx: &Ctx<'js>, host_err: &HostErr) {
    if let Some((saved, _)) = host_err.borrow_mut().take() {
        let _ = saved.restore(ctx);
    }
}

struct Shared {
    host_err: HostErr,
    max_value_bytes: usize,
    lossy: bool,
}

/// A sandboxed QuickJS runtime with its own heap and global scope. Not `Send`.
pub struct Runtime {
    ctx: rquickjs::Context,
    deadline: Rc<Cell<Option<Instant>>>,
    timed_out: Rc<Cell<bool>>,
    shared: Rc<Shared>,
    modules: Modules,
    busy: Cell<bool>,
}

impl Runtime {
    pub fn new(opts: Options) -> Result<Self, Error> {
        if opts.max_stack_size == 0 || opts.max_stack_size > MAX_STACK_LIMIT {
            return Err(Error::Engine(format!(
                "max_stack_size must be between 1 and {MAX_STACK_LIMIT} bytes"
            )));
        }
        let rt = rquickjs::Runtime::new().map_err(eng)?;
        rt.set_memory_limit(opts.memory_limit);
        rt.set_max_stack_size(opts.max_stack_size);
        let deadline: Rc<Cell<Option<Instant>>> = Rc::default();
        let timed_out: Rc<Cell<bool>> = Rc::default();
        let (d, t) = (deadline.clone(), timed_out.clone());
        rt.set_interrupt_handler(Some(Box::new(move || {
            let hit = d.get().is_some_and(|dl| Instant::now() >= dl);
            if hit {
                t.set(true);
            }
            hit
        })));
        let modules: Modules = Rc::default();
        rt.set_loader(StaticResolver(modules.clone()), StaticLoader(modules.clone()));
        let ctx = rquickjs::Context::full(&rt).map_err(eng)?;
        let console: Option<Rc<ConsoleFn>> = opts.on_console.map(Rc::from);
        let (max, lossy, buffer) = (opts.max_value_bytes, opts.lossy, opts.buffer);
        ctx.with(|ctx| {
            install_console(&ctx, console, max)
                .and_then(|()| install_web_bytes(&ctx))
                .and_then(|()| natives::install(&ctx, buffer))
                .and_then(|()| ctx.eval::<(), _>(NATIVE_GUARDS_JS))
                .and_then(|()| {
                    if lossy {
                        let f: Function = ctx.eval(PLAIN_JS)?;
                        let _ = ctx.store_userdata(Plain(f));
                    }
                    Ok(())
                })
        })
        .map_err(eng)?;
        Ok(Self {
            ctx,
            deadline,
            timed_out,
            shared: Rc::new(Shared { host_err: Rc::default(), max_value_bytes: max, lossy }),
            modules,
            busy: Cell::new(false),
        })
    }

    /// Evaluate a script (sloppy mode); a returned promise is settled by draining microtasks.
    pub fn eval(&self, code: &str, timeout: Option<Duration>) -> Result<Value, Error> {
        self.run(timeout, |ctx| eval_script(ctx, code))
    }

    /// Evaluate a module registered with [`add_static_module`](Self::add_static_module);
    /// returns its exports as an object.
    pub fn eval_module(&self, name: &str, timeout: Option<Duration>) -> Result<Value, Error> {
        let src = self.modules.borrow().get(name).cloned();
        let Some(src) = src else {
            return Err(Error::JavaScript {
                name: None,
                message: format!("module not found: {name}"),
                stack: String::new(),
            });
        };
        self.run(timeout, |ctx| {
            let (m, p) = Module::declare(ctx.clone(), name, src).catch(ctx)?.eval().catch(ctx)?;
            p.finish::<()>().catch(ctx)?;
            Ok(m.namespace().catch(ctx)?.into_value())
        })
    }

    /// Parse `code` without running it, in a throwaway pristine context.
    pub fn check_syntax(code: &str, module: bool) -> Result<(), Error> {
        let rt = rquickjs::Runtime::new().map_err(eng)?;
        rt.set_memory_limit(DEFAULT_MEMORY);
        rt.set_max_stack_size(DEFAULT_STACK);
        rt.set_loader(StubResolver, StubLoader);
        let ctx = rquickjs::Context::full(&rt).map_err(eng)?;
        ctx.with(|ctx| compile_only(&ctx, code, module).map_err(|e| js_error(&e)))
    }

    pub fn add_static_module(&self, name: &str, source: &str) {
        self.modules.borrow_mut().insert(name.to_string(), source.to_string());
    }

    /// Expose a Rust closure as a JS global function.
    pub fn bind_function<F>(&self, name: &str, f: F) -> Result<(), Error>
    where
        F: Fn(Vec<Value>) -> Result<Value, String> + 'static,
    {
        let f: Rc<HostFn> = Rc::new(f);
        self.ctx.with(|ctx| {
            let func = host_function(&ctx, f, self.shared.clone()).map_err(eng)?;
            ctx.globals().set(name, func).map_err(eng)
        })
    }

    /// Copy a value into a JS global.
    pub fn bind_value(&self, name: &str, value: &Value) -> Result<(), Error> {
        self.ctx.with(|ctx| {
            let v = to_js(&ctx, value, 0, &Budget::new(self.shared.max_value_bytes, false))?;
            ctx.globals().set(name, v).map_err(eng)
        })
    }

    fn run<'a>(
        &self,
        timeout: Option<Duration>,
        f: impl for<'js> FnOnce(&Ctx<'js>) -> Result<rquickjs::Value<'js>, CaughtError<'js>>,
    ) -> Result<Value, Error> {
        if self.busy.replace(true) {
            return Err(Error::Busy);
        }
        let _busy = BusyGuard(&self.busy);
        self.timed_out.set(false);
        self.deadline.set(timeout.map(|t| Instant::now() + t.min(Duration::from_secs(1_000_000_000))));
        let out = self.ctx.with(|ctx| {
            clear_stash(&ctx, &self.shared.host_err);
            let r = self.run_in(&ctx, f);
            clear_stash(&ctx, &self.shared.host_err);
            r
        });
        self.deadline.set(None);
        match out {
            Err(e) if self.timed_out.get() && e != Error::Timeout => Err(Error::Timeout),
            other => other,
        }
    }

    fn run_in<'js>(
        &self,
        ctx: &Ctx<'js>,
        f: impl FnOnce(&Ctx<'js>) -> Result<rquickjs::Value<'js>, CaughtError<'js>>,
    ) -> Result<Value, Error> {
        let v = f(ctx).and_then(|v| self.settle(ctx, v)).map_err(|e| self.map_err(ctx, e))?;
        self.convert_out(ctx, &v)
    }

    fn settle<'js>(&self, ctx: &Ctx<'js>, v: rquickjs::Value<'js>) -> Result<rquickjs::Value<'js>, CaughtError<'js>> {
        let Some(p) = v.clone().into_promise() else { return Ok(v) };
        loop {
            if let Some(r) = p.result::<rquickjs::Value>() {
                return r.catch(ctx);
            }
            if !ctx.execute_pending_job() {
                return Err(CaughtError::Error(rquickjs::Error::Unknown));
            }
        }
    }

    fn convert_out<'js>(&self, ctx: &Ctx<'js>, v: &rquickjs::Value<'js>) -> Result<Value, Error> {
        let normalized = if self.shared.lossy && v.is_object() {
            let f = ctx.userdata::<Plain>().map(|p| p.0.clone());
            let r = f.map(|f| f.call::<_, rquickjs::Value>((v.clone(),)));
            if self.timed_out.get() {
                let _ = ctx.catch();
                return Err(Error::Timeout);
            }
            r.and_then(Result::ok)
        } else {
            None
        };
        let v = normalized.as_ref().unwrap_or(v);
        from_js(v, 0, &Budget::new(self.shared.max_value_bytes, self.shared.lossy)).map_err(|e| {
            let _ = ctx.catch();
            if self.timed_out.get() { Error::Timeout } else { e }
        })
    }

    fn map_err<'js>(&self, ctx: &Ctx<'js>, e: CaughtError<'js>) -> Error {
        if self.timed_out.get() {
            return Error::Timeout;
        }
        let stashed = self.shared.host_err.borrow_mut().take().map(|(saved, msg)| (saved.restore(ctx).ok(), msg));
        let thrown = match &e {
            CaughtError::Exception(x) => Some(x.clone().into_value()),
            CaughtError::Value(v) => Some(v.clone()),
            CaughtError::Error(_) => None,
        };
        if let (Some((Some(saved), msg)), Some(thrown)) = (stashed, thrown) {
            if saved == thrown {
                return Error::Host(msg);
            }
        }
        js_error(&e)
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        self.ctx.with(|ctx| clear_stash(&ctx, &self.shared.host_err));
    }
}

fn js_error(e: &CaughtError<'_>) -> Error {
    let (name, message, stack) = match e {
        CaughtError::Exception(x) => (
            x.as_object().get::<_, Option<String>>("name").ok().flatten(),
            x.message().unwrap_or_default(),
            x.stack().unwrap_or_default(),
        ),
        CaughtError::Value(v) => (None, describe_thrown(v), String::new()),
        CaughtError::Error(rquickjs::Error::Unknown) => {
            (None, "promise never settled (no pending jobs)".to_string(), String::new())
        }
        CaughtError::Error(e) => (None, e.to_string(), String::new()),
    };
    Error::JavaScript { name, message, stack }
}

fn host_function<'js>(ctx: &Ctx<'js>, func: Rc<HostFn>, sh: Rc<Shared>) -> rquickjs::Result<Function<'js>> {
    Function::new(ctx.clone(), move |ctx: Ctx<'js>, args: Rest<rquickjs::Value<'js>>| -> rquickjs::Result<rquickjs::Value<'js>> {
        let call = || -> Result<rquickjs::Value<'js>, Error> {
            let budget = Budget::new(sh.max_value_bytes, sh.lossy);
            let a = args.0.iter().map(|v| from_js(v, 0, &budget)).collect::<Result<Vec<_>, _>>()?;
            let r = func(a).map_err(Error::Host)?;
            to_js(&ctx, &r, 0, &Budget::new(sh.max_value_bytes, false))
        };
        match call() {
            Ok(v) => Ok(v),
            Err(e) => {
                let msg = match e {
                    Error::Host(m) | Error::Conversion(m) | Error::Engine(m) => m,
                    other => other.to_string(),
                };
                // The guest learns only that a host function failed, never why.
                let ex = Exception::from_message(ctx.clone(), "host function failed")?;
                let val = ex.into_value();
                clear_stash(&ctx, &sh.host_err);
                *sh.host_err.borrow_mut() = Some((Persistent::save(&ctx, val.clone()), msg));
                Err(ctx.throw(val))
            }
        }
    })
}

fn install_console<'js>(ctx: &Ctx<'js>, cb: Option<Rc<ConsoleFn>>, max: usize) -> rquickjs::Result<()> {
    let console = Object::new(ctx.clone())?;
    for level in CONSOLE_LEVELS {
        let cb = cb.clone();
        let f = Function::new(ctx.clone(), move |args: Rest<rquickjs::Value<'js>>| -> rquickjs::Result<()> {
            if let Some(cb) = &cb {
                let budget = Budget::new(max, true);
                let a: Vec<Value> = args
                    .0
                    .iter()
                    .map(|v| from_js(v, 0, &budget).unwrap_or_else(|_| Value::String("[unprintable]".into())))
                    .collect();
                cb(level, &a);
            }
            Ok(())
        })?;
        console.set(level, f)?;
    }
    ctx.globals().set("console", console)
}
