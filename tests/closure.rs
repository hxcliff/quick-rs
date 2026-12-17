//! 宿主闭包与回调：闭包不依赖 async；宿主函数里回调 JS 时，异常与中断按 JS 的语义传回去。

use quick_rs::{Context, Error, Function, Runtime};
use std::{cell::RefCell, rc::Rc, time::Duration};

fn context() -> (Runtime, Context) {
    let runtime = Runtime::new();
    let context = runtime.context();
    (runtime, context)
}

/// `transaction(fn)`：调用 fn，正常返回记 commit，出错记 rollback 并把错误交还 JS。
fn install_transaction(ctx: &Context, log: Rc<RefCell<Vec<&'static str>>>) {
    let transaction = ctx.make_closure(1, move |_ctx, _this, args| {
        let result = Function::new(args[0].to_owned()).call(None, &[]);
        log.borrow_mut()
            .push(if result.is_ok() { "commit" } else { "rollback" });
        result
    });
    ctx.global()
        .set_property("transaction", transaction)
        .unwrap();
}

#[test]
fn closure_keeps_state_and_returns_values() {
    let (_rt, ctx) = context();
    let counter = Rc::new(RefCell::new(0));
    let seen = counter.clone();
    let next = ctx.make_closure(0, move |ctx, _this, _args| {
        *seen.borrow_mut() += 1;
        Ok(ctx.make_int(*seen.borrow()))
    });
    ctx.global().set_property("next", next).unwrap();
    let value = ctx.eval_global("next(); next(); next()", "t").unwrap();
    assert_eq!(value.to_i32().unwrap(), 3);
    assert_eq!(*counter.borrow(), 3);
}

#[test]
fn callback_result_flows_back() {
    let (_rt, ctx) = context();
    let log = Rc::new(RefCell::new(Vec::new()));
    install_transaction(&ctx, log.clone());
    let value = ctx.eval_global("transaction(() => 40 + 2)", "t").unwrap();
    assert_eq!(value.to_i32().unwrap(), 42);
    assert_eq!(*log.borrow(), ["commit"]);
}

#[test]
fn exception_from_callback_keeps_its_identity() {
    let (_rt, ctx) = context();
    let log = Rc::new(RefCell::new(Vec::new()));
    install_transaction(&ctx, log.clone());
    let value = ctx
        .eval_global(
            r#"
            class BusinessError extends Error {
              constructor(message, status) { super(message); this.name = "BusinessError"; this.status = status; }
            }
            let caught;
            try { transaction(() => { throw new BusinessError("优惠超额", 100010); }); }
            catch (e) { caught = e; }
            [caught instanceof BusinessError, caught.status, caught.message].join("|")
            "#,
            "t",
        )
        .unwrap();
    assert_eq!(value.to_string().unwrap(), "true|100010|优惠超额");
    assert_eq!(*log.borrow(), ["rollback"]);
}

#[test]
fn thrown_primitive_survives_the_round_trip() {
    let (_rt, ctx) = context();
    install_transaction(&ctx, Rc::default());
    let value = ctx
        .eval_global(
            "try { transaction(() => { throw 7; }); } catch (e) { typeof e + ':' + e }",
            "t",
        )
        .unwrap();
    assert_eq!(value.to_string().unwrap(), "number:7");
}

#[test]
fn host_errors_become_js_errors() {
    let (_rt, ctx) = context();
    let fail = ctx.make_closure(0, |_ctx, _this, _args| Err(Error::Argument("参数不对")));
    ctx.global().set_property("fail", fail).unwrap();
    let value = ctx
        .eval_global(
            "try { fail(); } catch (e) { (e instanceof Error) + '|' + e.message }",
            "t",
        )
        .unwrap();
    assert_eq!(value.to_string().unwrap(), "true|参数不对");
}

#[test]
fn uncaught_exception_reaches_rust_with_details() {
    let (_rt, ctx) = context();
    install_transaction(&ctx, Rc::default());
    let error = ctx
        .eval_global("transaction(() => { throw new TypeError('坏了'); })", "t")
        .unwrap_err();
    match error {
        Error::Exception(exception) => {
            assert_eq!(exception.name, "TypeError");
            assert_eq!(exception.message, "坏了");
        }
        other => panic!("{other:?}"),
    }
}

/// 回调里超时：宿主看到中断（据此回滚），JS 的 try/catch 也拦不住，整个调用以中断结束。
#[test]
fn interrupt_inside_callback_cannot_be_swallowed() {
    let (rt, ctx) = context();
    let log = Rc::new(RefCell::new(Vec::new()));
    install_transaction(&ctx, log.clone());
    let _budget = rt.interrupt(Some(Duration::from_millis(100)));
    let result = ctx.eval_global(
        "let swallowed = false; try { transaction(() => { for (;;) {} }); } catch (e) { swallowed = true; } 'finished'",
        "t",
    );
    assert!(
        matches!(result, Err(Error::Interrupted)),
        "{:?}",
        result.map(|_| ())
    );
    assert_eq!(*log.borrow(), ["rollback"]);
}

/// 宿主函数逐条把数据交给 JS 回调，回调里还能再调宿主函数（可重入）。
#[test]
fn host_can_iterate_into_js_reentrantly() {
    let (_rt, ctx) = context();
    let each = ctx.make_closure(1, |ctx, _this, args| {
        let callback = Function::new(args[0].to_owned());
        for n in 0..3 {
            let item = ctx.make_int(n);
            callback.call(None, &[item.borrow()])?;
        }
        Ok(ctx.make_int(3))
    });
    let double = ctx.make_closure(
        1,
        |ctx, _this, args| Ok(ctx.make_int(args[0].to_i32()? * 2)),
    );
    let global = ctx.global();
    global.set_property("each", each).unwrap();
    global.set_property("double", double).unwrap();
    let value = ctx
        .eval_global("let sum = 0; each(n => { sum += double(n); }); sum", "t")
        .unwrap();
    assert_eq!(value.to_i32().unwrap(), 6);
}
