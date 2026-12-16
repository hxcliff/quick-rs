use crate::{
    error::Error,
    value::{self, Value},
};
use quickjs_sys as sys;

pub struct Module {
    value: Value,
    evaluation: Value,
}

impl Module {
    /// 对 [`Context::eval_module`](crate::Context::eval_module) 编译出的模块求值。
    ///
    /// 顶层代码抛错返回 `Exception`，被中断返回 `Interrupted`；顶层 await 的值已就绪时，
    /// 返回前模块已经跑完。顶层还在等真正的异步结果（计时器等）时照样返回 `Ok`，
    /// 结果见 [`Module::evaluation`]。
    pub fn new(value: Value) -> Result<Self, Error> {
        let ctx = value.context().clone();
        let raw = value::dup(ctx.as_raw(), value.raw());
        let raw = unsafe { sys::JS_EvalFunction(ctx.as_raw(), raw) };

        let evaluation = ctx.check(Value::from_raw(ctx.clone(), raw))?;
        ctx.settle_evaluation(&evaluation)?;
        Ok(Module { value, evaluation })
    }

    /// 模块求值的 Promise。顶层还在等异步结果时，可以用它等模块跑完
    /// （`async` 特性下包成 [`Promise`](crate::Promise) 去 await）。
    pub fn evaluation(&self) -> &Value {
        &self.evaluation
    }

    pub fn namespace(&self) -> Result<Value, Error> {
        let ctx = self.value.context();
        let ptr = value::ptr_of(self.value.raw()).cast::<sys::JSModuleDef>();

        let raw = unsafe { sys::JS_GetModuleNamespace(ctx.as_raw(), ptr) };
        ctx.check(Value::from_raw(ctx.clone(), raw))
    }

    pub fn get(&self, name: impl AsRef<str>) -> Result<Value, Error> {
        self.namespace()?.get_property(name)
    }
}
