# Embedding Tiger in Rust

[Guide index](README.md) | [Running and Building](running-and-building.md) | [Runtime and Errors](runtime-and-errors.md)

`tiger_evaluator::Embedder` hosts Tiger inside a Rust application as a persistent scripting or macro runtime. Unlike one-shot `Evaluator::execute`, an `Embedder` keeps a global environment across calls, exposes native host values, functions, and modules to scripts, lets Rust invoke Tiger functions by name, and supports cooperative cancellation alongside step limits.

## Scope model

`Embedder` layers four scopes from innermost to outermost:

1. **User global scope**: declarations created by `Embedder::load` (`var`, `const`, `function`, `class`, `enum`, `import`). Persists across `load` and `call`; cleared by `Embedder::reset`.
2. **Host scope**: constants and native closures registered via `define_value` and `define_function`. Read-only from Tiger scripts and preserved across `reset`.
3. **Per-run built-ins**: `random`, `secrets`, and `sys` (rebuilt on `reset` and `set_arguments`).
4. **Shared built-ins**: stateless Tiger built-ins and modules (`print`, `len`, `math`, `algo`, `json`, `time`, `regex`, `api`).

`Embedder` is single-threaded because Tiger values use `Rc` and `RefCell`. Keep one `Embedder` on the thread that runs scripts; to cancel from another thread, pass an `Arc<AtomicBool>` to `set_cancel_flag`.

## Quick example

The example below exposes an in-memory cell map as a `"gridcraft"` host module, loads a macro script, and invokes its `on_edit` handler from Rust (covered by `documentation_embedding_example_runs_as_documented` in `crates/tiger-evaluator/tests/embed.rs`):

```rust
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use tiger_evaluator::{host_function, Embedder, Value};

let cells = Rc::new(RefCell::new(BTreeMap::<String, Value>::new()));
cells.borrow_mut().insert("A1".to_string(), Value::int(12));
cells.borrow_mut().insert("A2".to_string(), Value::int(30));

let mut embedder = Embedder::new(Box::new(std::io::sink()));
embedder.set_max_steps(100_000);

let cells_get = cells.clone();
let cells_set = cells.clone();
embedder
    .define_module(
        "gridcraft",
        vec![
            (
                "get_cell".to_string(),
                host_function("get_cell", move |args, _| {
                    let addr = args
                        .first()
                        .and_then(Value::as_str)
                        .ok_or_else(|| "expected cell name".to_string())?;
                    Ok(cells_get.borrow().get(addr).cloned().unwrap_or(Value::Null))
                }),
            ),
            (
                "set_cell".to_string(),
                host_function("set_cell", move |args, _| {
                    let addr = args
                        .first()
                        .and_then(Value::as_str)
                        .ok_or_else(|| "expected cell name".to_string())?;
                    let val = args.get(1).cloned().unwrap_or(Value::Null);
                    cells_set.borrow_mut().insert(addr.to_string(), val);
                    Ok(Value::Null)
                }),
            ),
        ],
    )
    .expect("register host module");

embedder
    .load(
        r#"
        import * as sheet from "gridcraft";

        function on_edit(event) {
            const total = sheet.get_cell("A1") + sheet.get_cell("A2");
            sheet.set_cell("A3", total);
            return {"edited": event["cell"], "total": total};
        }
        "#,
        "macros.tg",
    )
    .expect("load script");

let event = Value::string_dict([("cell", Value::from("A2"))]);
let reply = embedder.call("on_edit", &[event]).expect("call on_edit");
assert_eq!(reply.dict_get("edited").and_then(|v| v.as_str().map(str::to_string)).as_deref(), Some("A2"));
assert_eq!(reply.dict_get("total").and_then(|v| v.as_i64()), Some(42));
assert_eq!(cells.borrow().get("A3").and_then(Value::as_i64), Some(42));
```

## Host bindings and modules

- `embedder.define_value(name, value)` binds a host constant visible to every script.
- `embedder.define_function(name, closure)` binds a Rust closure `Fn(&[Value], &[Keyword]) -> Result<Value, String> + 'static` as a global constant function. Host state is captured by the closure (typically via `Rc<RefCell<...>>`).
- `embedder.define_module(name, members)` registers a native module that scripts import using any of Tiger's three import forms:
  - `import * as sheet from "gridcraft";`
  - `import "gridcraft" as sheet;`
  - `import { get_cell, set_cell as put_cell } from "gridcraft";`

Host modules do not require a `ModuleLoader` and do not need a `.tg` suffix. Build function entries for `define_module` with `tiger_evaluator::host_function(name, closure)`.

Returning `Err(message)` from a host closure raises a positioned runtime error at the Tiger call site; scripts can catch it with `try`/`catch`.

## Loading, calling, inspecting, and resetting

- `embedder.load(source, filename) -> Result<(), ScriptError>` parses and executes top-level code in the persistent global scope. Multiple `load` calls share the same global scope.
- `embedder.call(name, args) -> Result<Value, ScriptError>` invokes a global Tiger function, bound method, host function, or class constructor with positional arguments.
- `embedder.call_with_keywords(name, args, keywords) -> Result<Value, ScriptError>` passes both positional and keyword arguments.
- `embedder.get(name) -> Option<Value>` reads a binding from the user global scope or host scope.
- `embedder.has_function(name) -> bool` returns `true` when `name` is bound in the user global scope or host scope to a function, bound method, or host function. Built-ins such as `sum` or `print` return `false` unless shadowed by user or host bindings.
- `embedder.reset()` clears user globals, functions, classes, and cached `.tg` file modules while keeping host values, host functions, and host modules intact.

Configure host services with `set_input`, `set_loader`, `set_filesystem`, `set_arguments`, and `set_engine`. Both `Engine::Auto` (compiled bytecode) and `Engine::Tree` (tree-walker) are supported and produce the same results.

## Marshalling values and keywords

`tiger_object::Value` (re-exported by `tiger_evaluator`) provides constructors, `From` conversions, and accessors for host interop:

| Tiger type | Constructors / `From` | Accessors |
| --- | --- | --- |
| `null` | `Value::null()`, `Value::from(None::<T>)` | `is_null() -> bool` |
| `bool` | `Value::bool(b)`, `Value::from(b)` | `as_bool() -> Option<bool>` |
| `number` (integer) | `Value::int(n)`, `Value::from(n)` (`i32`, `i64`) | `as_i64() -> Option<i64>` (finite whole numbers in `i64` range) |
| `number` (float) | `Value::float(x)`, `Value::from(x)` (`f64`) | `as_f64() -> Option<f64>` |
| `string` | `Value::string(s)`, `Value::from(s)` (`&str`, `String`) | `as_str() -> Option<&str>` |
| `list` | `Value::list(vec)`, `Value::from(vec)` | `as_list() -> Option<Vec<Value>>`, `as_list_ref()` |
| `dict` | `Value::dict(pairs) -> Result<Value, String>`, `Value::string_dict(pairs)` | `as_dict()`, `as_dict_ref()`, `dict_get(key)` |

Build keyword argument lists with `Keyword::new(name, value)`, the `Keywords` builder (`Keywords::new().with("decimals", 2)`), or `keywords([("prefix", Value::string("$"))])`.

## Errors, step limits, and cancellation

`load` and `call` return `ScriptError`, which implements `Display` and `std::error::Error`:

- `message`: bare diagnostic text.
- `kind`: category string (`"syntax error"`, `"throw"`, `"interrupted"`, `"step limit"`, `"exit"`, or a typed runtime kind such as `"zero division"`, `"undefined name"`, `"assertion failed"`, or `"runtime error"`).
- `origin`: `file:line:column` source location when available.
- `value`: `Some(thrown_value)` for an uncaught `throw` (or `Some(status_code)` for non-zero `sys.exit`), and `None` for syntax and normal runtime diagnostics.

Control script runtime with two orthogonal safeguards, both enforced on `Engine::Auto` and `Engine::Tree` and uncatchable by Tiger `try`/`catch`/`finally`:

- **Step limit**: `embedder.set_max_steps(limit)` caps each `load` or `call` (`0` disables the limit). Exceeding it stops with `kind == "step limit"`.
- **Cancel flag**: `embedder.set_cancel_flag(flag)` accepts an `Rc<AtomicBool>` or `Arc<AtomicBool>`. Setting the flag to `true` stops execution with `kind == "interrupted"`, even when `max_steps` is `0`. Call `embedder.clear_cancel_flag()` to detach it.
