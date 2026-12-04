//! Embedded JavaScript, powered by QuickJS ([rquickjs](https://docs.rs/rquickjs)).
//!
//! The default build is a plain Rust library with no Python dependency:
//!
//! ```
//! use jsbox::{Runtime, Options, Value};
//!
//! let rt = Runtime::new(Options::default()).unwrap();
//! assert_eq!(rt.eval("1 + 2", None).unwrap(), Value::Int(3));
//! ```
//!
//! The same engine also ships as the `jsbox` Python package; that build enables
//! the `extension-module` feature (see `pyproject.toml`).

mod engine;
mod natives;
#[cfg(feature = "python-bindings")]
mod python;
mod runtime;

pub use runtime::{Error, HostFn, Options, Runtime, Value};
