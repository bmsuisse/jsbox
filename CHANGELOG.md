# Changelog

## 0.2.0

- New: native Rust crate. `jsbox` on crates.io is a Python-free library
  (`jsbox::Runtime`, `Options`, `Value`, `Error`) with eval, ES modules, host
  functions, console capture, timeouts and memory limits. The default build
  does not link Python.
- The Python package is unchanged; its bindings now sit behind the
  `python-bindings` / `extension-module` Cargo features (enabled by maturin).
- Fix: `check_syntax` handed QuickJS a buffer that was not NUL-terminated.
- Releases are automatic: bump `version` in `Cargo.toml` (+ this file) and merge
  to `main`; PyPI, crates.io, the tag and the GitHub Release follow.

## 0.1.3

See the git history.
