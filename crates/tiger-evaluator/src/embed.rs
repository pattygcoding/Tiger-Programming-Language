//! Embedding API for hosting Tiger inside a Rust application.
//!
//! [`Embedder`] owns an [`Evaluator`] plus a persistent global scope layered above
//! host-defined bindings and Tiger's built-ins. A host registers native values,
//! functions, and modules once, loads one or more scripts with [`Embedder::load`],
//! invokes Tiger entry points from Rust with [`Embedder::call`] or
//! [`Embedder::call_with_keywords`], and clears user state between runs with
//! [`Embedder::reset`].

use std::fmt;
use std::io::{BufRead, Write};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tiger_ast::Base;
use tiger_object as object;
use tiger_object::{Env, Keyword, Module, Value};

use crate::{builtins, compiler, error_kind, Engine, Evaluator, FileSystem, ModuleLoader, Signal};

/// A cooperative cancellation handle shared between the host and evaluator.
///
/// Accepts either a single-threaded `Rc<AtomicBool>` or a cross-thread
/// `Arc<AtomicBool>` via `From`. When the atomic flag is set to `true`, both
/// execution engines stop with a fatal [`ScriptError`] whose `kind` is
/// `"interrupted"`.
#[derive(Clone)]
pub struct CancelFlag(CancelSwitch);

#[derive(Clone)]
enum CancelSwitch {
    Local(Rc<AtomicBool>),
    Shared(Arc<AtomicBool>),
}

impl CancelFlag {
    /// Reports whether the host has requested cancellation.
    #[inline]
    pub fn is_cancelled(&self) -> bool {
        match &self.0 {
            CancelSwitch::Local(flag) => flag.load(Ordering::Relaxed),
            CancelSwitch::Shared(flag) => flag.load(Ordering::Relaxed),
        }
    }
}

impl From<Rc<AtomicBool>> for CancelFlag {
    fn from(flag: Rc<AtomicBool>) -> CancelFlag {
        CancelFlag(CancelSwitch::Local(flag))
    }
}

impl From<Arc<AtomicBool>> for CancelFlag {
    fn from(flag: Arc<AtomicBool>) -> CancelFlag {
        CancelFlag(CancelSwitch::Shared(flag))
    }
}

/// A structured error returned by [`Embedder::load`], [`Embedder::call`], and
/// [`Embedder::call_with_keywords`].
///
/// Populated from parser syntax errors (`kind == "syntax error"`), runtime
/// diagnostics (using Tiger's typed error kinds such as `"zero division"`,
/// `"undefined name"`, `"assertion failed"`, `"step limit"`, and `"interrupted"`),
/// and uncaught `throw` values (`value` retains the thrown Tiger value).
#[derive(Clone)]
pub struct ScriptError {
    pub message: String,
    pub kind: String,
    pub origin: String,
    pub value: Option<Value>,
}

impl ScriptError {
    /// Builds a syntax error by splitting a positioned parser diagnostic into
    /// `origin` and `message`.
    fn from_syntax_error(diagnostic: &str, filename: &str) -> ScriptError {
        let (origin, message) = split_diagnostic(diagnostic, filename);
        ScriptError { message, kind: "syntax error".to_string(), origin, value: None }
    }

    /// Builds an interruption error when a cancel flag is already set before execution.
    fn interrupted(origin: impl Into<String>) -> ScriptError {
        ScriptError { message: "execution interrupted".to_string(), kind: "interrupted".to_string(), origin: origin.into(), value: None }
    }

    /// Converts an evaluator [`Signal`] into either a normal return value or a
    /// structured [`ScriptError`].
    fn from_signal(signal: Signal) -> Result<Value, ScriptError> {
        match signal {
            Signal::Runtime { error, .. } => {
                Err(ScriptError { message: error.message.clone(), kind: error.kind.clone(), origin: error.origin.clone(), value: None })
            }
            Signal::Throw { value, origin } => {
                if let Value::Error(error) = &value {
                    let origin = if origin.is_empty() { error.origin.clone() } else { origin };
                    Err(ScriptError { message: error.message.clone(), kind: error.kind.clone(), origin, value: Some(value) })
                } else {
                    Err(ScriptError {
                        message: format!("uncaught throw: {}", object::format(&value)),
                        kind: "throw".to_string(),
                        origin,
                        value: Some(value),
                    })
                }
            }
            Signal::Exit(exit) => {
                if exit.code == 0 && exit.message.is_none() {
                    Ok(Value::Null)
                } else {
                    let message = exit.message.unwrap_or_else(|| format!("script exited with status {}", exit.code));
                    Err(ScriptError {
                        message,
                        kind: "exit".to_string(),
                        origin: String::new(),
                        value: Some(Value::int(i64::from(exit.code))),
                    })
                }
            }
            Signal::Return(value) => Ok(value),
            Signal::Break(_) | Signal::Continue(_) => Ok(Value::Null),
        }
    }
}

impl fmt::Display for ScriptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.origin.is_empty() {
            write!(f, "{}", self.message)
        } else {
            write!(f, "{}: {}", self.origin, self.message)
        }
    }
}

impl fmt::Debug for ScriptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScriptError")
            .field("message", &self.message)
            .field("kind", &self.kind)
            .field("origin", &self.origin)
            .field("value", &self.value.as_ref().map(object::format))
            .finish()
    }
}

impl std::error::Error for ScriptError {}

/// Splits a positioned parser diagnostic (`file:line:column: message` or
/// `line:column: message`) into `(origin, message)`.
fn split_diagnostic(diagnostic: &str, filename: &str) -> (String, String) {
    let prefix_offset = if !filename.is_empty() {
        let with_colon = format!("{}:", filename);
        if diagnostic.starts_with(&with_colon) {
            with_colon.len()
        } else {
            0
        }
    } else {
        0
    };
    let tail = &diagnostic[prefix_offset..];
    if let Some((coords, message)) = tail.split_once(": ") {
        let valid_coords = coords.split_once(':').is_some_and(|(line, col)| {
            !line.is_empty() && !col.is_empty() && line.bytes().all(|b| b.is_ascii_digit()) && col.bytes().all(|b| b.is_ascii_digit())
        });
        if valid_coords {
            let origin_end = prefix_offset + coords.len();
            return (diagnostic[..origin_end].to_string(), message.to_string());
        }
    }
    (filename.to_string(), diagnostic.to_string())
}

/// Wraps a Rust closure as a Tiger native function value suitable for
/// [`Embedder::define_module`] or [`Embedder::define_value`].
pub fn host_function<F>(name: &str, f: F) -> Value
where
    F: Fn(&[Value], &[Keyword]) -> Result<Value, String> + 'static,
{
    Value::Builtin(object::Builtin::new(name, move |_host, args, keywords| f(args, keywords)))
}

/// Persistent host runtime for embedding Tiger as a scripting or macro language.
///
/// The lexical scope chain is:
/// `shared built-ins` -> `per-run built-ins (random, secrets, sys)` -> `host scope` -> `user global scope`.
///
/// Host bindings registered through [`Embedder::define_value`] and
/// [`Embedder::define_function`] live in the host scope as constants and survive
/// [`Embedder::reset`], while script declarations live in the user global scope
/// and persist across [`Embedder::load`] and [`Embedder::call`] until reset.
pub struct Embedder {
    evaluator: Evaluator,
    host_env: Env,
    global_env: Env,
}

impl Embedder {
    /// Creates an embedder writing `print` output to `output`.
    pub fn new(output: Box<dyn Write>) -> Embedder {
        let evaluator = Evaluator::new(output);
        let builtins_env = builtins::install(&evaluator.arguments);
        let host_env = object::Environment::new(Some(builtins_env));
        let global_env = object::Environment::new(Some(host_env.clone()));
        Embedder { evaluator, host_env, global_env }
    }

    /// Connects or clears the input stream used by Tiger's `input()` built-in.
    pub fn set_input(&mut self, input: Option<Box<dyn BufRead>>) {
        self.evaluator.input = input;
    }

    /// Configures the module loader used for `.tg` file imports.
    ///
    /// Host modules registered with [`Embedder::define_module`] do not require a loader.
    pub fn set_loader(&mut self, loader: Option<Rc<dyn ModuleLoader>>) {
        self.evaluator.loader = loader;
    }

    /// Configures the filesystem backend used by Tiger's file built-ins.
    pub fn set_filesystem(&mut self, filesystem: Option<Box<dyn FileSystem>>) {
        self.evaluator.filesystem = filesystem;
    }

    /// Sets the `sys.argv` list exposed to scripts.
    pub fn set_arguments(&mut self, arguments: Vec<String>) {
        self.evaluator.arguments = arguments;
        // Rebuild the per-run built-in scope so `sys.argv` reflects the new slice
        // while preserving all host bindings and user globals above it.
        self.host_env.borrow_mut().parent = Some(builtins::install(&self.evaluator.arguments));
        object::invalidate_name_reads();
    }

    /// Selects the execution engine (`Engine::Auto` or `Engine::Tree`).
    pub fn set_engine(&mut self, engine: Engine) {
        self.evaluator.engine = engine;
    }

    /// Returns the currently selected execution engine.
    pub fn engine(&self) -> Engine {
        self.evaluator.engine
    }

    /// Sets the per-invocation step limit (`0` disables the limit).
    pub fn set_max_steps(&mut self, max_steps: u64) {
        self.evaluator.max_steps = max_steps;
    }

    /// Returns the per-invocation step limit.
    pub fn max_steps(&self) -> u64 {
        self.evaluator.max_steps
    }

    /// Installs a cooperative cancellation flag checked on both engines.
    pub fn set_cancel_flag(&mut self, flag: impl Into<CancelFlag>) {
        self.evaluator.set_cancel_flag(flag);
    }

    /// Removes any configured cooperative cancellation flag.
    pub fn clear_cancel_flag(&mut self) {
        self.evaluator.clear_cancel_flag();
    }

    /// Read-only access to the owned [`Evaluator`].
    pub fn evaluator(&self) -> &Evaluator {
        &self.evaluator
    }

    /// Mutable access to the owned [`Evaluator`].
    pub fn evaluator_mut(&mut self) -> &mut Evaluator {
        &mut self.evaluator
    }

    /// Binds a host constant visible to every script loaded into this embedder.
    pub fn define_value(&mut self, name: &str, value: Value) -> Result<(), String> {
        if name.is_empty() {
            return Err("binding name cannot be empty".to_string());
        }
        object::define(&self.host_env, name, value, true)
    }

    /// Binds a native Rust closure as a constant Tiger function visible to every script.
    pub fn define_function<F>(&mut self, name: &str, f: F) -> Result<(), String>
    where
        F: Fn(&[Value], &[Keyword]) -> Result<Value, String> + 'static,
    {
        if name.is_empty() {
            return Err("function name cannot be empty".to_string());
        }
        self.define_value(name, host_function(name, f))
    }

    /// Registers a native host module importable by scripts via `import * as alias from "<name>";`,
    /// `import "<name>" as alias;`, or `import { member } from "<name>";`.
    pub fn define_module(&mut self, name: &str, members: Vec<(String, Value)>) -> Result<(), String> {
        if name.is_empty() {
            return Err("module name cannot be empty".to_string());
        }
        if self.evaluator.host_modules.contains_key(name) {
            return Err(format!("module {:?} is already registered", name));
        }
        let env = object::Environment::new(None);
        for (member_name, value) in members {
            if member_name.is_empty() {
                return Err(format!("module {:?} contains an empty member name", name));
            }
            object::define(&env, &member_name, value, true)?;
        }
        let module = Module::new(name.to_string(), env);
        self.evaluator.host_modules.insert(name.to_string(), module);
        Ok(())
    }

    /// Parses and runs top-level Tiger source in the persistent global environment.
    ///
    /// Top-level variables, functions, classes, and imports stay bound for later
    /// [`Embedder::load`] and [`Embedder::call`] invocations until [`Embedder::reset`].
    pub fn load(&mut self, source: &str, filename: &str) -> Result<(), ScriptError> {
        let program = tiger_parser::parse_source(source, filename).map_err(|err| ScriptError::from_syntax_error(&err, filename))?;
        self.prepare_invocation(filename);
        if self.evaluator.is_cancelled() {
            return Err(ScriptError::interrupted(filename));
        }
        let outcome: Result<(), Signal> = match self.evaluator.engine {
            Engine::Tree => self.evaluator.block(&program.statements, &self.global_env).map(|_| ()),
            Engine::Auto => match compiler::compile_persistent(&program.statements, filename) {
                Ok(chunk) => self.evaluator.run_chunk(&chunk, &self.global_env).map(|_| ()),
                Err(compiler::Unsupported) => self.evaluator.block(&program.statements, &self.global_env).map(|_| ()),
            },
        };
        match outcome {
            Ok(()) => Ok(()),
            Err(signal) => ScriptError::from_signal(signal).map(|_| ()),
        }
    }

    /// Invokes a global callable by name with positional arguments.
    pub fn call(&mut self, name: &str, args: &[Value]) -> Result<Value, ScriptError> {
        self.call_with_keywords(name, args, &[])
    }

    /// Invokes a global callable by name with positional and keyword arguments.
    pub fn call_with_keywords(&mut self, name: &str, args: &[Value], keywords: &[Keyword]) -> Result<Value, ScriptError> {
        self.evaluator.steps = 0;
        self.evaluator.depth = 0;
        self.evaluator.loading.clear();
        self.evaluator.import_depth = 0;
        if self.evaluator.is_cancelled() {
            return Err(ScriptError::interrupted(""));
        }
        let callee = object::get(&self.global_env, name).map_err(|message| ScriptError {
            kind: error_kind(&message).to_string(),
            message,
            origin: String::new(),
            value: None,
        })?;
        let base = call_origin(&callee);
        let mut owned_args = args.to_vec();
        let env = self.global_env.clone();
        match self.evaluator.call(&base, callee, &mut owned_args, keywords, &env) {
            Ok(value) => Ok(value),
            Err(signal) => ScriptError::from_signal(signal),
        }
    }

    /// Reads a binding from the user global scope or host scope, or `None` if absent.
    pub fn get(&self, name: &str) -> Option<Value> {
        object::get_own(&self.global_env, name).or_else(|| object::get_own(&self.host_env, name))
    }

    /// Reports whether `name` is bound in the user global scope or host scope to a
    /// callable function, bound method, or host function.
    pub fn has_function(&self, name: &str) -> bool {
        matches!(self.get(name), Some(Value::Function(_) | Value::BoundMethod(_) | Value::Builtin(_)))
    }

    /// Clears all user-defined globals, functions, classes, and cached file modules
    /// while keeping host-defined values, functions, and modules intact.
    pub fn reset(&mut self) {
        self.evaluator.modules.clear();
        self.evaluator.loading.clear();
        self.evaluator.import_depth = 0;
        self.evaluator.steps = 0;
        self.evaluator.depth = 0;
        // Refresh the per-run built-in layer so `random` / `secrets` / `sys` start
        // clean between runs while keeping `host_env` bindings untouched.
        self.host_env.borrow_mut().parent = Some(builtins::install(&self.evaluator.arguments));
        self.global_env = object::Environment::new(Some(self.host_env.clone()));
        object::invalidate_name_reads();
    }

    fn prepare_invocation(&mut self, filename: &str) {
        self.evaluator.steps = 0;
        self.evaluator.depth = 0;
        self.evaluator.loading.clear();
        self.evaluator.import_depth = 0;
        self.evaluator.source_path = filename.to_string();
        if !filename.is_empty() {
            self.evaluator.loading.push(filename.to_string());
        }
        self.global_env.borrow_mut().source_path = filename.to_string();
    }
}

/// Picks the best diagnostic origin for a Rust-initiated call.
fn call_origin(callee: &Value) -> Base {
    match callee {
        Value::Function(function) => function.declaration.base.clone(),
        Value::BoundMethod(bound) => bound.method.function.declaration.base.clone(),
        _ => Base { line: 1, column: 1, source: Rc::from("<host>") },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn silent_embedder() -> Embedder {
        Embedder::new(Box::new(std::io::sink()))
    }

    #[test]
    fn split_diagnostic_extracts_origin_and_message() {
        assert_eq!(
            split_diagnostic("macro.tg:3:12: expected \";\"", "macro.tg"),
            ("macro.tg:3:12".to_string(), "expected \";\"".to_string())
        );
        assert_eq!(
            split_diagnostic("C:\\sheets\\macro.tg:2:1: unexpected token", "C:\\sheets\\macro.tg"),
            ("C:\\sheets\\macro.tg:2:1".to_string(), "unexpected token".to_string())
        );
        assert_eq!(split_diagnostic("1:5: bad syntax", ""), ("1:5".to_string(), "bad syntax".to_string()));
        assert_eq!(split_diagnostic("plain error", "file.tg"), ("file.tg".to_string(), "plain error".to_string()));
    }

    #[test]
    fn rejects_empty_and_duplicate_host_bindings_and_modules() {
        let mut embedder = silent_embedder();
        assert!(embedder.define_value("", Value::int(1)).is_err());
        assert!(embedder.define_function("", |_, _| Ok(Value::Null)).is_err());
        assert!(embedder.define_module("", Vec::new()).is_err());

        embedder.define_value("RATE", Value::float(0.05)).expect("define value");
        assert!(embedder.define_value("RATE", Value::float(0.1)).is_err());
        assert!(embedder.define_function("RATE", |_, _| Ok(Value::Null)).is_err());

        embedder.define_module("host", vec![("version".to_string(), Value::int(1))]).expect("define module");
        assert!(embedder.define_module("host", Vec::new()).is_err());
        assert!(embedder.define_module("dup_members", vec![("a".to_string(), Value::int(1)), ("a".to_string(), Value::int(2))]).is_err());
        assert!(embedder.define_module("empty_member", vec![("".to_string(), Value::int(1))]).is_err());
    }

    #[test]
    fn call_reports_undefined_and_non_callable_errors() {
        let mut embedder = silent_embedder();
        let missing = embedder.call("does_not_exist", &[]).expect_err("undefined name");
        assert_eq!(missing.kind, "undefined name");
        assert!(missing.message.contains("does_not_exist"));
        assert!(missing.value.is_none());

        embedder.load("const answer = 42;", "test.tg").expect("load");
        assert!(!embedder.has_function("answer"));
        let non_callable = embedder.call("answer", &[]).expect_err("not callable");
        assert_eq!(non_callable.kind, "runtime error");
        assert!(non_callable.message.contains("not callable"));
        // Verify ScriptError implements Display and std::error::Error.
        let err_ref: &dyn std::error::Error = &non_callable;
        assert!(err_ref.to_string().contains("not callable"));
    }

    #[test]
    fn pre_cancelled_flag_stops_load_and_call_immediately() {
        let flag = Rc::new(AtomicBool::new(true));
        let mut embedder = silent_embedder();
        embedder.set_cancel_flag(flag.clone());
        let err = embedder.load("const x = 1;", "cancel.tg").expect_err("cancelled load");
        assert_eq!(err.kind, "interrupted");
        assert_eq!(err.origin, "cancel.tg");

        flag.store(false, Ordering::Relaxed);
        embedder.load("function ping() { return 1; }", "cancel.tg").expect("load after uncancel");
        flag.store(true, Ordering::Relaxed);
        let err = embedder.call("ping", &[]).expect_err("cancelled call");
        assert_eq!(err.kind, "interrupted");

        embedder.clear_cancel_flag();
        let result = embedder.call("ping", &[]).expect("call after clear");
        assert_eq!(result.as_i64(), Some(1));
    }

    #[test]
    fn shared_arc_cancel_flag_works_for_cross_thread_signalling() {
        let flag = Arc::new(AtomicBool::new(false));
        let mut embedder = silent_embedder();
        embedder.set_cancel_flag(flag.clone());
        let trigger = flag.clone();
        embedder
            .define_function("trip", move |_, _| {
                trigger.store(true, Ordering::Relaxed);
                Ok(Value::Null)
            })
            .expect("define trip");
        embedder.load("function work() { trip(); while (true) {} }", "work.tg").expect("load");
        let err = embedder.call("work", &[]).expect_err("interrupted");
        assert_eq!(err.kind, "interrupted");
    }

    #[test]
    fn script_cannot_reassign_host_constants() {
        let mut embedder = silent_embedder();
        embedder.define_value("MAX_ROWS", Value::int(1000)).expect("define");
        let err = embedder.load("MAX_ROWS = 5;", "bad.tg").expect_err("const reassign");
        assert_eq!(err.kind, "constant reassignment");
        assert!(err.origin.starts_with("bad.tg:"));
    }

    #[test]
    fn sys_exit_surfaces_cleanly_without_aborting_host() {
        let mut embedder = silent_embedder();
        embedder.load("sys.exit(0);", "exit0.tg").expect("exit 0 succeeds");
        let err = embedder.load("sys.exit(3);", "exit3.tg").expect_err("exit 3 fails");
        assert_eq!(err.kind, "exit");
        assert_eq!(err.value.and_then(|v| v.as_i64()), Some(3));
    }
}
