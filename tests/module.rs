//! 模块求值：顶层代码的异常、中断要报出来，不能当成加载成功。
//!
//! quickjs-ng 支持模块顶层 await，模块求值的结果是一个 Promise：顶层抛错、被中断，
//! 都体现为这个 Promise 被拒绝，而不是 `JS_EvalFunction` 返回异常。

use quick_rs::{Context, Error, Module, Runtime};
use std::time::Duration;

fn context() -> (Runtime, Context) {
    let runtime = Runtime::new();
    let context = runtime.context();
    (runtime, context)
}

fn load(ctx: &Context, source: &str) -> Result<Module, Error> {
    Module::new(ctx.eval_module(source, "m")?)
}

#[test]
fn healthy_module_loads() {
    let (_rt, ctx) = context();
    let module = load(&ctx, "export const x = 7;").unwrap();
    assert_eq!(module.get("x").unwrap().to_i32().unwrap(), 7);
}

#[test]
fn top_level_throw_is_an_exception() {
    let (_rt, ctx) = context();
    let result = load(&ctx, "export const x = 1; throw new TypeError('boom');");
    match result {
        Err(Error::Exception(e)) => {
            assert_eq!(e.name, "TypeError");
            assert_eq!(e.message, "boom");
        }
        other => panic!("应报异常, got {:?}", other.map(|_| ())),
    }
}

#[test]
fn thrown_non_error_values_are_reported() {
    let (_rt, ctx) = context();
    match load(&ctx, "throw 'plain string';") {
        Err(Error::Exception(e)) => assert!(e.message.contains("plain string"), "{e}"),
        other => panic!("应报异常, got {:?}", other.map(|_| ())),
    }
}

#[test]
fn interrupted_top_level_is_interrupted() {
    let (rt, ctx) = context();
    let compiled = ctx.eval_module("for (;;) {}", "m").unwrap();
    let result = {
        let _guard = rt.interrupt(Some(Duration::from_millis(20)));
        Module::new(compiled)
    };
    assert!(
        matches!(result, Err(Error::Interrupted)),
        "got {:?}",
        result.map(|_| ())
    );

    // 运行时照常可用
    assert_eq!(ctx.eval_global("1 + 1", "t").unwrap().to_i32().unwrap(), 2);
}

#[test]
fn top_level_await_on_settled_values_completes() {
    let (_rt, ctx) = context();
    let module = load(&ctx, "export let x = 1; x = await Promise.resolve(41) + 1;").unwrap();
    assert_eq!(module.get("x").unwrap().to_i32().unwrap(), 42);
}

#[test]
fn throw_after_top_level_await_is_an_exception() {
    let (_rt, ctx) = context();
    match load(
        &ctx,
        "await Promise.resolve(); throw new RangeError('late');",
    ) {
        Err(Error::Exception(e)) => assert_eq!(e.message, "late"),
        other => panic!("应报异常, got {:?}", other.map(|_| ())),
    }
}

#[test]
fn failed_import_is_an_exception() {
    let (_rt, ctx) = context();
    // 默认加载器找不到这个文件
    let result = ctx
        .eval_module("import x from './definitely-missing.js';", "m")
        .and_then(Module::new);
    assert!(
        matches!(result, Err(Error::Exception(_))),
        "got {:?}",
        result.map(|_| ())
    );
}
