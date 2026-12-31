//! Integration tests for the Rust embedding API (`tiger_evaluator::embed`).
//!
//! Uses an in-memory fake spreadsheet host backed by `Rc<RefCell<BTreeMap<..>>>`
//! and runs every hosted scenario on both [`Engine::Auto`] and [`Engine::Tree`]
//! to verify that both engines agree.

mod common;

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::io::Cursor;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};

use tiger_evaluator::{host_function, keywords, BundleLoader, Embedder, Engine, Keyword, Keywords, MemoryFileSystem, Value};

const ENGINES: [Engine; 2] = [Engine::Auto, Engine::Tree];

/// Fake in-memory workbook used by the integration tests.
#[derive(Default)]
struct FakeWorkbook {
    cells: BTreeMap<String, Value>,
    log: Vec<String>,
}

/// Builds an `Embedder` wired to a shared [`FakeWorkbook`] with both global host
/// functions (`log_event`, `echo_all`) and a registered `"gridcraft"` host module.
fn make_spreadsheet_embedder(engine: Engine) -> (Embedder, Rc<RefCell<FakeWorkbook>>, common::Shared) {
    let workbook = Rc::new(RefCell::new(FakeWorkbook::default()));
    let output = common::Shared::new();
    let mut embedder = Embedder::new(Box::new(common::Shared(output.0.clone())));
    embedder.set_engine(engine);

    embedder.define_value("WORKBOOK_NAME", Value::string("Q4 Budget")).expect("define WORKBOOK_NAME");
    embedder.define_value("MAX_COLUMNS", Value::int(26)).expect("define MAX_COLUMNS");

    let wb_log = workbook.clone();
    embedder
        .define_function("log_event", move |args, kw| {
            let tag = args.first().and_then(Value::as_str).ok_or_else(|| "log_event expects a string tag".to_string())?;
            let level = kw.iter().find(|entry| entry.name == "level").and_then(|entry| entry.value.as_str()).unwrap_or("info");
            wb_log.borrow_mut().log.push(format!("{}:{}", level, tag));
            Ok(Value::int(wb_log.borrow().log.len() as i64))
        })
        .expect("define log_event");

    // Host function exercising marshalling of every scalar and collection type.
    embedder
        .define_function("inspect_payload", |args, kw| {
            if args.len() != 6 {
                return Err(format!("inspect_payload expects 6 arguments, got {}", args.len()));
            }
            let flag = args[0].as_bool().ok_or_else(|| "arg 0 must be bool".to_string())?;
            let integer = args[1].as_i64().ok_or_else(|| "arg 1 must be int".to_string())?;
            let decimal = args[2].as_f64().ok_or_else(|| "arg 2 must be float".to_string())?;
            let label = args[3].as_str().ok_or_else(|| "arg 3 must be string".to_string())?;
            if !args[4].is_null() {
                return Err("arg 4 must be null".to_string());
            }
            let items = args[5].as_list().ok_or_else(|| "arg 5 must be list".to_string())?;
            let meta = kw.iter().find(|entry| entry.name == "meta").map(|entry| entry.value.clone()).unwrap_or(Value::Null);
            let owner = meta.dict_get("owner").and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();
            let sum: f64 = items.iter().filter_map(Value::as_f64).sum();
            Ok(Value::string_dict([
                ("ok", Value::bool(flag)),
                ("next_int", Value::int(integer + 1)),
                ("doubled", Value::float(decimal * 2.0)),
                ("upper", Value::string(&label.to_uppercase())),
                ("empty", Value::null()),
                ("list_sum", Value::float(sum)),
                ("owner", Value::string(&owner)),
                ("echo_list", Value::list(vec![Value::bool(!flag), Value::int(integer), Value::string(label)])),
            ]))
        })
        .expect("define inspect_payload");

    let wb_get = workbook.clone();
    let wb_set = workbook.clone();
    let wb_range = workbook.clone();
    embedder
        .define_module(
            "gridcraft",
            vec![
                ("VERSION".to_string(), Value::string("0.1")),
                (
                    "get_cell".to_string(),
                    host_function("get_cell", move |args, kw| {
                        if !kw.is_empty() || args.len() != 1 {
                            return Err("get_cell expects 1 cell address".to_string());
                        }
                        let addr = args[0].as_str().ok_or_else(|| "cell address must be a string".to_string())?;
                        Ok(wb_get.borrow().cells.get(addr).cloned().unwrap_or(Value::Null))
                    }),
                ),
                (
                    "set_cell".to_string(),
                    host_function("set_cell", move |args, kw| {
                        if !kw.is_empty() || args.len() != 2 {
                            return Err("set_cell expects (address, value)".to_string());
                        }
                        let addr = args[0].as_str().ok_or_else(|| "cell address must be a string".to_string())?;
                        wb_set.borrow_mut().cells.insert(addr.to_string(), args[1].clone());
                        Ok(Value::Null)
                    }),
                ),
                (
                    "get_range".to_string(),
                    host_function("get_range", move |args, _kw| {
                        let addresses = args
                            .first()
                            .and_then(Value::as_list)
                            .ok_or_else(|| "get_range expects a list of cell addresses".to_string())?;
                        let cells = &wb_range.borrow().cells;
                        let mut out = Vec::with_capacity(addresses.len());
                        for item in addresses {
                            let addr = item.as_str().ok_or_else(|| "range address must be a string".to_string())?;
                            out.push(cells.get(addr).cloned().unwrap_or(Value::Null));
                        }
                        Ok(Value::list(out))
                    }),
                ),
            ],
        )
        .expect("define gridcraft module");

    (embedder, workbook, output)
}

#[test]
fn marshals_all_scalar_and_collection_types_across_host_boundary_on_both_engines() {
    for engine in ENGINES {
        let (mut embedder, _workbook, _output) = make_spreadsheet_embedder(engine);
        embedder
            .load(
                r#"
                function roundtrip() {
                    return inspect_payload(
                        true,
                        41,
                        3.25,
                        "cell",
                        null,
                        [10, 20.5, 9.5],
                        meta={"owner": "finance"}
                    );
                }
                "#,
                "marshal.tg",
            )
            .expect("load marshal.tg");

        let result = embedder.call("roundtrip", &[]).expect("call roundtrip");
        assert_eq!(result.dict_get("ok").and_then(|v| v.as_bool()), Some(true), "{:?}", engine);
        assert_eq!(result.dict_get("next_int").and_then(|v| v.as_i64()), Some(42), "{:?}", engine);
        assert_eq!(result.dict_get("doubled").and_then(|v| v.as_f64()), Some(6.5), "{:?}", engine);
        assert_eq!(result.dict_get("upper").and_then(|v| v.as_str().map(str::to_string)).as_deref(), Some("CELL"), "{:?}", engine);
        assert!(result.dict_get("empty").is_some_and(|v| v.is_null()), "{:?}", engine);
        assert_eq!(result.dict_get("list_sum").and_then(|v| v.as_f64()), Some(40.0), "{:?}", engine);
        assert_eq!(result.dict_get("owner").and_then(|v| v.as_str().map(str::to_string)).as_deref(), Some("finance"), "{:?}", engine);
        let echo = result.dict_get("echo_list").and_then(|v| v.as_list()).expect("echo_list");
        assert_eq!(echo.len(), 3, "{:?}", engine);
        assert_eq!(echo[0].as_bool(), Some(false));
        assert_eq!(echo[1].as_i64(), Some(41));
        assert_eq!(echo[2].as_str(), Some("cell"));
    }
}

#[test]
fn registered_host_module_supports_all_tiger_import_forms_on_both_engines() {
    for engine in ENGINES {
        let (mut embedder, workbook, output) = make_spreadsheet_embedder(engine);
        workbook.borrow_mut().cells.insert("A1".to_string(), Value::int(10));
        workbook.borrow_mut().cells.insert("A2".to_string(), Value::float(2.5));

        embedder
            .load(
                r#"
                import * as sheet from "gridcraft";
                import "gridcraft" as gc;
                import { get_cell, set_cell as put_cell } from "gridcraft";

                function recalc() {
                    const values = sheet.get_range(["A1", "A2", "A3"]);
                    const total = values[0] + values[1];
                    put_cell("B1", total);
                    print(WORKBOOK_NAME, gc.VERSION, get_cell("B1"));
                    return total;
                }
                "#,
                "recalc.tg",
            )
            .expect("load recalc.tg");

        // A second load with its own named import must not collide with the first load's
        // hidden import binding.
        embedder
            .load(
                r#"
                import { get_cell as read_cell } from "gridcraft";
                function read_b1() {
                    return read_cell("B1");
                }
                "#,
                "reader.tg",
            )
            .expect("load reader.tg");

        let total = embedder.call("recalc", &[]).expect("call recalc");
        assert_eq!(total.as_f64(), Some(12.5), "{:?}", engine);
        assert_eq!(workbook.borrow().cells.get("B1").and_then(Value::as_f64), Some(12.5), "{:?}", engine);
        assert_eq!(embedder.call("read_b1", &[]).expect("read_b1").as_f64(), Some(12.5), "{:?}", engine);
        assert_eq!(output.text(), "Q4 Budget 0.1 12.5\n", "{:?}", engine);
    }
}

#[test]
fn globals_and_functions_persist_across_calls_and_reset_clears_user_state_only() {
    for engine in ENGINES {
        let (mut embedder, workbook, _output) = make_spreadsheet_embedder(engine);
        embedder
            .load(
                r#"
                import * as sheet from "gridcraft";
                var edit_count = 0;

                function on_edit(event) {
                    edit_count += 1;
                    const addr = event["cell"];
                    const val = event["value"];
                    sheet.set_cell(addr, val);
                    log_event(addr, level="audit");
                    return {"count": edit_count, "stored": sheet.get_cell(addr)};
                }
                "#,
                "handlers.tg",
            )
            .expect("load handlers.tg");

        assert!(embedder.has_function("on_edit"), "{:?}", engine);
        assert!(!embedder.has_function("edit_count"), "{:?}", engine);
        assert!(!embedder.has_function("sum"), "built-ins must not report as user/host macros");
        assert_eq!(embedder.get("edit_count").and_then(|v| v.as_i64()), Some(0));

        let ev1 = Value::string_dict([("cell", Value::from("C1")), ("value", Value::from(100))]);
        let r1 = embedder.call("on_edit", &[ev1]).expect("first on_edit");
        assert_eq!(r1.dict_get("count").and_then(|v| v.as_i64()), Some(1));
        assert_eq!(r1.dict_get("stored").and_then(|v| v.as_i64()), Some(100));

        let ev2 = Value::string_dict([("cell", Value::from("C2")), ("value", Value::from("done"))]);
        let r2 = embedder.call("on_edit", &[ev2]).expect("second on_edit");
        assert_eq!(r2.dict_get("count").and_then(|v| v.as_i64()), Some(2));
        assert_eq!(r2.dict_get("stored").and_then(|v| v.as_str().map(str::to_string)).as_deref(), Some("done"));
        assert_eq!(embedder.get("edit_count").and_then(|v| v.as_i64()), Some(2));
        assert_eq!(workbook.borrow().log, vec!["audit:C1", "audit:C2"]);

        // Load a second script that references the first script's globals.
        embedder.load("function current_count() { return edit_count; }", "inspect.tg").expect("load inspect.tg");
        assert_eq!(embedder.call("current_count", &[]).expect("current_count").as_i64(), Some(2));

        // Reset clears user globals and functions while keeping host bindings and modules.
        embedder.reset();
        assert!(embedder.get("edit_count").is_none(), "{:?}", engine);
        assert!(!embedder.has_function("on_edit"), "{:?}", engine);
        assert!(!embedder.has_function("current_count"), "{:?}", engine);
        assert_eq!(embedder.get("WORKBOOK_NAME").and_then(|v| v.as_str().map(str::to_string)).as_deref(), Some("Q4 Budget"));
        assert!(embedder.has_function("log_event"));

        // Host module and host constants still work after reset.
        embedder
            .load(
                r#"
                import * as sheet from "gridcraft";
                function check_after_reset() {
                    return [WORKBOOK_NAME, MAX_COLUMNS, sheet.get_cell("C1")];
                }
                "#,
                "after_reset.tg",
            )
            .expect("load after reset");
        let after = embedder.call("check_after_reset", &[]).expect("call after reset").as_list().expect("list");
        assert_eq!(after[0].as_str(), Some("Q4 Budget"));
        assert_eq!(after[1].as_i64(), Some(26));
        assert_eq!(after[2].as_i64(), Some(100));
    }
}

#[test]
fn call_supports_keywords_defaults_and_reports_arity_and_throw_errors_on_both_engines() {
    for engine in ENGINES {
        let (mut embedder, _workbook, _output) = make_spreadsheet_embedder(engine);
        embedder
            .load(
                r#"
                function format_cell(cell, value, prefix = "$", decimals = 2) {
                    return f"{cell}={prefix}{value}:{decimals}";
                }

                function fail_with_payload(code) {
                    throw {"code": code, "reason": "invalid formula"};
                }

                function fail_with_division() {
                    return 10 / 0;
                }

                function rethrow_runtime() {
                    try {
                        const bad = 1 / 0;
                        return bad;
                    } catch (err) {
                        throw err;
                    }
                }
                "#,
                "errors.tg",
            )
            .expect("load errors.tg");

        // Positional + keyword arguments via Keywords builder and keywords() helper.
        let kw = Keywords::new().with("decimals", 0).with("prefix", "USD ");
        let formatted =
            embedder.call_with_keywords("format_cell", &[Value::string("D4"), Value::int(50)], &kw).expect("call_with_keywords");
        assert_eq!(formatted.as_str(), Some("D4=USD 50:0"), "{:?}", engine);

        let kw2 = keywords([("prefix", Value::string("#"))]);
        let formatted2 =
            embedder.call_with_keywords("format_cell", &[Value::string("D5"), Value::int(7)], &kw2).expect("call_with_keywords default");
        assert_eq!(formatted2.as_str(), Some("D5=#7:2"), "{:?}", engine);

        // Wrong arity (too few and too many) + unknown keyword.
        let too_few = embedder.call("format_cell", &[Value::string("A1")]).expect_err("too few args");
        assert_eq!(too_few.kind, "runtime error", "{:?}", engine);
        assert!(too_few.message.contains("expects 4 arguments, got 1") || too_few.message.contains("missing required"), "{}", too_few);
        assert!(too_few.origin.starts_with("errors.tg:"), "{}", too_few.origin);

        let too_many = embedder
            .call("format_cell", &[Value::int(1), Value::int(2), Value::int(3), Value::int(4), Value::int(5)])
            .expect_err("too many args");
        assert!(too_many.message.contains("expects 4 arguments, got 5"), "{}", too_many);

        let bad_kw = embedder
            .call_with_keywords("format_cell", &[Value::string("A1"), Value::int(1)], &[Keyword::new("unknown", true)])
            .expect_err("unknown keyword");
        assert!(bad_kw.message.contains("unexpected keyword"), "{}", bad_kw);

        // Thrown value preserved in ScriptError.value with kind and origin.
        let thrown = embedder.call("fail_with_payload", &[Value::int(422)]).expect_err("thrown");
        assert_eq!(thrown.kind, "throw", "{:?}", engine);
        assert!(thrown.origin.starts_with("errors.tg:"), "origin was {:?}", thrown.origin);
        let payload = thrown.value.expect("thrown payload");
        assert_eq!(payload.dict_get("code").and_then(|v| v.as_i64()), Some(422));
        assert_eq!(payload.dict_get("reason").and_then(|v| v.as_str().map(str::to_string)).as_deref(), Some("invalid formula"));

        // Typed runtime error propagates kind and origin.
        let div0 = embedder.call("fail_with_division", &[]).expect_err("div0");
        assert_eq!(div0.kind, "zero division", "{:?}", engine);
        assert!(div0.origin.starts_with("errors.tg:"), "origin was {:?}", div0.origin);
        assert!(div0.value.is_none());

        // Re-thrown runtime error preserves kind, origin, and Error value.
        let rethrown = embedder.call("rethrow_runtime", &[]).expect_err("rethrow");
        assert_eq!(rethrown.kind, "zero division", "{:?}", engine);
        assert!(rethrown.origin.starts_with("errors.tg:"), "origin was {:?}", rethrown.origin);
        assert!(matches!(rethrown.value, Some(Value::Error(_))));
    }
}

#[test]
fn syntax_error_from_load_reports_file_line_and_column_on_both_engines() {
    for engine in ENGINES {
        let (mut embedder, _workbook, _output) = make_spreadsheet_embedder(engine);
        let err = embedder.load("const ok = 1;\nconst broken = ;\n", "sheet_macro.tg").expect_err("syntax error");
        assert_eq!(err.kind, "syntax error", "{:?}", engine);
        assert_eq!(err.origin, "sheet_macro.tg:2:16", "{:?}", engine);
        assert!(err.value.is_none());
        let displayed = err.to_string();
        assert!(displayed.starts_with("sheet_macro.tg:2:16: "), "got {:?}", displayed);
    }
}

#[test]
fn max_steps_stops_infinite_loop_on_both_engines() {
    for engine in ENGINES {
        let (mut embedder, _workbook, _output) = make_spreadsheet_embedder(engine);
        embedder.set_max_steps(500);
        embedder
            .load(
                r#"
                function spin() {
                    var i = 0;
                    while (true) {
                        i += 1;
                    }
                }
                "#,
                "loop.tg",
            )
            .expect("load loop.tg");

        let err = embedder.call("spin", &[]).expect_err("step limit exceeded");
        assert_eq!(err.kind, "step limit", "{:?}", engine);
        assert!(err.message.contains("step limit"), "{}", err);
        assert!(err.origin.starts_with("loop.tg:"), "origin was {:?}", err.origin);
    }
}

#[test]
fn cancel_flag_stops_long_loop_even_with_try_catch_and_unlimited_steps_on_both_engines() {
    for engine in ENGINES {
        let (mut embedder, _workbook, _output) = make_spreadsheet_embedder(engine);
        embedder.set_max_steps(0); // Unlimited steps: cancellation must still fire.
        let cancel = Rc::new(AtomicBool::new(false));
        embedder.set_cancel_flag(cancel.clone());

        let cancel_clone = cancel.clone();
        embedder
            .define_function("cancel_after_ten", move |args, _kw| {
                if args.first().and_then(Value::as_i64).is_some_and(|n| n >= 10) {
                    cancel_clone.store(true, Ordering::Relaxed);
                }
                Ok(Value::Null)
            })
            .expect("define cancel_after_ten");

        embedder
            .load(
                r#"
                var finally_ran = false;
                function guarded_loop() {
                    try {
                        var n = 0;
                        while (true) {
                            n += 1;
                            cancel_after_ten(n);
                        }
                    } catch (err) {
                        return "swallowed";
                    } finally {
                        finally_ran = true;
                    }
                }
                "#,
                "cancel_loop.tg",
            )
            .expect("load cancel_loop.tg");

        let err = embedder.call("guarded_loop", &[]).expect_err("interrupted");
        assert_eq!(err.kind, "interrupted", "{:?}", engine);
        assert!(err.message.contains("interrupted"), "{}", err);
        assert!(err.origin.starts_with("cancel_loop.tg:"), "origin was {:?}", err.origin);
        assert_eq!(embedder.get("finally_ran").and_then(|v| v.as_bool()), Some(false), "{:?}", engine);
    }
}

#[test]
fn host_function_errors_are_catchable_in_tiger_and_surface_when_uncaught() {
    for engine in ENGINES {
        let (mut embedder, _workbook, _output) = make_spreadsheet_embedder(engine);
        embedder
            .load(
                r#"
                import * as sheet from "gridcraft";
                function safe_read() {
                    try {
                        return sheet.get_cell(123);
                    } catch (err) {
                        return err["message"];
                    }
                }
                function unsafe_read() {
                    return sheet.get_cell(123);
                }
                "#,
                "host_err.tg",
            )
            .expect("load");

        let caught = embedder.call("safe_read", &[]).expect("caught");
        assert_eq!(caught.as_str(), Some("cell address must be a string"), "{:?}", engine);

        let uncaught = embedder.call("unsafe_read", &[]).expect_err("uncaught");
        assert_eq!(uncaught.message, "cell address must be a string", "{:?}", engine);
        assert!(uncaught.origin.starts_with("host_err.tg:"), "origin was {:?}", uncaught.origin);
    }
}

#[test]
fn forwards_input_filesystem_loader_and_arguments_on_both_engines() {
    for engine in ENGINES {
        let output = common::Shared::new();
        let mut embedder = Embedder::new(Box::new(common::Shared(output.0.clone())));
        embedder.set_engine(engine);
        embedder.set_input(Some(Box::new(Cursor::new(b"Alice\n".to_vec()))));
        embedder.set_filesystem(Some(Box::new(MemoryFileSystem::default())));
        embedder.set_arguments(vec!["workbook.tg".to_string(), "--sheet=Q1".to_string()]);
        let mut sources = HashMap::new();
        sources.insert("helper.tg".to_string(), "export function greet(name) { return \"Hi, \" + name; }\n".to_string());
        let mut paths = HashMap::new();
        let mut from_main = HashMap::new();
        from_main.insert("helper.tg".to_string(), "helper.tg".to_string());
        paths.insert("main.tg".to_string(), from_main);
        embedder.set_loader(Some(Rc::new(BundleLoader { sources, paths })));
        embedder.define_module("host", vec![("tag".to_string(), Value::string("v1"))]).expect("define module");

        embedder
            .load(
                r#"
                import { greet } from "helper.tg";
                import * as host from "host";

                function run_all() {
                    const who = input();
                    write_file("note.txt", greet(who) + " " + host.tag);
                    return [read_file("note.txt"), sys.argv[1]];
                }
                "#,
                "main.tg",
            )
            .expect("load");

        let result = embedder.call("run_all", &[]).expect("run_all").as_list().expect("list");
        assert_eq!(result[0].as_str(), Some("Hi, Alice v1"), "{:?}", engine);
        assert_eq!(result[1].as_str(), Some("--sheet=Q1"), "{:?}", engine);
    }
}

#[test]
fn documentation_embedding_example_runs_as_documented() {
    // Mirrors the end-to-end Rust host example in `docs/embedding.md`.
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
                        let addr = args.first().and_then(Value::as_str).ok_or_else(|| "expected cell name".to_string())?;
                        Ok(cells_get.borrow().get(addr).cloned().unwrap_or(Value::Null))
                    }),
                ),
                (
                    "set_cell".to_string(),
                    host_function("set_cell", move |args, _| {
                        let addr = args.first().and_then(Value::as_str).ok_or_else(|| "expected cell name".to_string())?;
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
}

#[test]
fn top_level_fallback_constructs_and_bound_methods_persist_across_engines() {
    for engine in ENGINES {
        let (mut embedder, _workbook, _output) = make_spreadsheet_embedder(engine);
        // Destructuring falls back to the tree-walker under `Engine::Auto`; globals
        // and bound methods declared here must still persist for later loads and calls.
        embedder
            .load(
                r#"
                const [left, right] = [10, 32];
                class Accumulator {
                    var total = 0;
                    Accumulator(start) { this.total = start; }
                    function add(delta) {
                        this.total += delta;
                        return this.total;
                    }
                }
                const acc = Accumulator(left + right);
                const bump = acc.add;
                "#,
                "fallback.tg",
            )
            .expect("load fallback.tg");

        assert!(embedder.has_function("bump"), "{:?}", engine);
        assert_eq!(embedder.call("bump", &[Value::int(8)]).expect("bump").as_i64(), Some(50), "{:?}", engine);
        // A second load (compiled under `Auto`) reads globals from the fallback load.
        embedder.load("function read_pair() { return left + right; }", "compiled.tg").expect("load compiled.tg");
        assert_eq!(embedder.call("read_pair", &[]).expect("read_pair").as_i64(), Some(42), "{:?}", engine);
    }
}

#[test]
fn imported_file_module_can_import_registered_host_module_on_both_engines() {
    for engine in ENGINES {
        let (mut embedder, workbook, _output) = make_spreadsheet_embedder(engine);
        workbook.borrow_mut().cells.insert("Z9".to_string(), Value::int(77));
        let mut sources = HashMap::new();
        sources.insert(
            "helpers.tg".to_string(),
            "import * as sheet from \"gridcraft\";\nexport function read_z9() { return sheet.get_cell(\"Z9\"); }\n".to_string(),
        );
        let mut paths = HashMap::new();
        let mut from_main = HashMap::new();
        from_main.insert("helpers.tg".to_string(), "helpers.tg".to_string());
        paths.insert("main.tg".to_string(), from_main);
        embedder.set_loader(Some(Rc::new(BundleLoader { sources, paths })));

        embedder
            .load(
                r#"
                import { read_z9 } from "helpers.tg";
                function fetch() { return read_z9(); }
                "#,
                "main.tg",
            )
            .expect("load main.tg");
        assert_eq!(embedder.call("fetch", &[]).expect("fetch").as_i64(), Some(77), "{:?}", engine);
    }
}

#[test]
fn top_level_load_enforces_max_steps_and_cancel_flag_on_both_engines() {
    for engine in ENGINES {
        let (mut embedder, _workbook, _output) = make_spreadsheet_embedder(engine);
        embedder.set_max_steps(200);
        let err = embedder.load("while (true) {}", "top_limit.tg").expect_err("step limit");
        assert_eq!(err.kind, "step limit", "{:?}", engine);
        assert!(err.origin.starts_with("top_limit.tg:"), "{}", err.origin);

        let cancel = Rc::new(AtomicBool::new(false));
        embedder.set_max_steps(0);
        embedder.set_cancel_flag(cancel.clone());
        let trigger = cancel.clone();
        embedder
            .define_function("stop_now", move |_, _| {
                trigger.store(true, Ordering::Relaxed);
                Ok(Value::Null)
            })
            .expect("define stop_now");
        let err = embedder.load("stop_now(); while (true) {}", "top_cancel.tg").expect_err("interrupted");
        assert_eq!(err.kind, "interrupted", "{:?}", engine);
        assert!(err.origin.starts_with("top_cancel.tg:"), "{}", err.origin);
    }
}
