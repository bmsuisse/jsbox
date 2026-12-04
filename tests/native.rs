//! Python-free API tests: `cargo test` (default features, no libpython).
use jsbox::{Error, Options, Runtime, Value};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

type Calls = Rc<RefCell<Vec<(String, Vec<Value>)>>>;

fn rt() -> Runtime {
    Runtime::new(Options::default()).unwrap()
}

#[test]
fn eval_converts_values() {
    let rt = rt();
    assert_eq!(rt.eval("1 + 2", None).unwrap(), Value::Int(3));
    assert_eq!(rt.eval("1.5", None).unwrap(), Value::Float(1.5));
    assert_eq!(rt.eval("'hi'", None).unwrap(), Value::String("hi".into()));
    assert_eq!(rt.eval("null", None).unwrap(), Value::Null);
    assert_eq!(rt.eval("2n ** 80n", None).unwrap(), Value::BigInt("1208925819614629174706176".into()));
    assert_eq!(
        rt.eval("({a: [1, 2], b: 'x'})", None).unwrap(),
        Value::Object(vec![
            ("a".into(), Value::Array(vec![Value::Int(1), Value::Int(2)])),
            ("b".into(), Value::String("x".into())),
        ])
    );
    assert_eq!(rt.eval("new Uint8Array([1,2,3])", None).unwrap(), Value::Bytes(vec![1, 2, 3]));
}

#[test]
fn promises_are_settled() {
    assert_eq!(rt().eval("Promise.resolve(7).then(x => x * 6)", None).unwrap(), Value::Int(42));
}

#[test]
fn javascript_errors_carry_name_and_message() {
    match rt().eval("throw new TypeError('boom')", None) {
        Err(Error::JavaScript { name, message, .. }) => {
            assert_eq!(name.as_deref(), Some("TypeError"));
            assert_eq!(message, "boom");
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn timeout_interrupts_and_runtime_stays_usable() {
    let rt = rt();
    assert_eq!(rt.eval("while (true) {}", Some(Duration::from_millis(50))), Err(Error::Timeout));
    assert_eq!(rt.eval("1", None).unwrap(), Value::Int(1));
}

#[test]
fn memory_limit_is_enforced() {
    let rt = Runtime::new(Options { memory_limit: 2 * 1024 * 1024, ..Options::default() }).unwrap();
    assert!(rt.eval("const a = []; while (true) a.push(new Array(1000).fill(1));", None).is_err());
}

#[test]
fn host_functions_and_bound_values() {
    let rt = rt();
    rt.bind_function("add", |args| match args.as_slice() {
        [Value::Int(a), Value::Int(b)] => Ok(Value::Int(a + b)),
        _ => Err("bad args".into()),
    })
    .unwrap();
    rt.bind_value("cfg", &Value::Object(vec![("n".into(), Value::Int(5))])).unwrap();
    assert_eq!(rt.eval("add(cfg.n, 4)", None).unwrap(), Value::Int(9));
}

#[test]
fn host_error_reaches_caller_but_guest_sees_generic_message() {
    let rt = rt();
    rt.bind_function("fail", |_| Err("secret detail".into())).unwrap();
    assert_eq!(rt.eval("fail()", None), Err(Error::Host("secret detail".into())));
    assert_eq!(
        rt.eval("try { fail() } catch (e) { e.message }", None).unwrap(),
        Value::String("host function failed".into())
    );
}

#[test]
fn console_callback_receives_calls() {
    let seen: Calls = Rc::default();
    let s = seen.clone();
    let rt = Runtime::new(Options {
        on_console: Some(Box::new(move |lvl, args| s.borrow_mut().push((lvl.into(), args.to_vec())))),
        ..Options::default()
    })
    .unwrap();
    rt.eval("console.log('a', 1)", None).unwrap();
    assert_eq!(seen.borrow()[0], ("log".to_string(), vec![Value::String("a".into()), Value::Int(1)]));
}

#[test]
fn static_modules() {
    let rt = rt();
    rt.add_static_module("lib", "export const x = 2;");
    rt.add_static_module("main", "import { x } from 'lib'; export const y = x * 21;");
    match rt.eval_module("main", None).unwrap() {
        Value::Object(p) => assert!(p.contains(&("y".to_string(), Value::Int(42)))),
        v => panic!("{v:?}"),
    }
}

#[test]
fn check_syntax_does_not_run_code() {
    assert!(Runtime::check_syntax("let x = 1;", false).is_ok());
    assert!(matches!(Runtime::check_syntax("let = = ;", false), Err(Error::JavaScript { .. })));
    assert!(Runtime::check_syntax("import a from 'x'; export default a;", true).is_ok());
}

#[test]
fn reentrant_eval_is_refused_not_deadlocked() {
    let rt = Rc::new(rt());
    let inner = rt.clone();
    rt.bind_function("again", move |_| Ok(Value::String(format!("{:?}", inner.eval("1", None))))).unwrap();
    assert_eq!(rt.eval("again()", None).unwrap(), Value::String("Err(Busy)".into()));
}

#[test]
fn web_bytes_and_buffer() {
    let rt = Runtime::new(Options { buffer: true, ..Options::default() }).unwrap();
    assert_eq!(rt.eval("btoa('hi')", None).unwrap(), Value::String("aGk=".into()));
    assert_eq!(rt.eval("Buffer.from('abc').toString('hex')", None).unwrap(), Value::String("616263".into()));
}
