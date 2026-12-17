use crate::{
    error::{Error, Exception},
    runtime::Runtime,
    value::{self, Number, Value},
};
use quickjs_sys as sys;
use std::{
    ffi::{c_int, c_void, CString},
    rc::{Rc, Weak},
};

pub(crate) struct ContextInner {
    raw: *mut sys::JSContext,
    rt: Runtime,
}

impl Drop for ContextInner {
    fn drop(&mut self) {
        unsafe {
            let opaque = sys::JS_GetContextOpaque(self.raw);
            if !opaque.is_null() {
                drop(Weak::from_raw(opaque as *const ContextInner));
            }
            sys::JS_FreeContext(self.raw);
        }
    }
}

#[derive(Clone)]
pub struct Context(Rc<ContextInner>);

impl Context {
    pub(crate) fn new(rt: Runtime) -> Self {
        let raw = unsafe {
            let raw = sys::JS_NewContext(rt.as_raw());
            sys::JS_AddIntrinsicRegExpCompiler(raw);
            raw
        };
        let inner = Rc::new(ContextInner { raw, rt });

        let weak = Rc::downgrade(&inner);
        unsafe { sys::JS_SetContextOpaque(raw, Weak::into_raw(weak) as *mut c_void) };

        Context(inner)
    }

    pub fn runtime(&self) -> &Runtime {
        &self.0.rt
    }

    pub fn global(&self) -> Value {
        let raw = unsafe { sys::JS_GetGlobalObject(self.as_raw()) };
        Value::from_raw(self.clone(), raw)
    }

    pub fn eval(
        &self,
        source: impl AsRef<str>,
        name: impl AsRef<str>,
        flags: i32,
    ) -> Result<Value, Error> {
        let source = source.as_ref();
        let c_source = CString::new(source).map_err(|_| Error::NulString)?;
        let c_name = CString::new(name.as_ref()).map_err(|_| Error::NulString)?;
        let raw = unsafe {
            sys::JS_Eval(
                self.as_raw(),
                c_source.as_ptr(),
                source.len(),
                c_name.as_ptr(),
                flags,
            )
        };
        self.check(Value::from_raw(self.clone(), raw))
    }

    pub fn eval_global(
        &self,
        source: impl AsRef<str>,
        name: impl AsRef<str>,
    ) -> Result<Value, Error> {
        self.eval(source, name, sys::JS_EVAL_TYPE_GLOBAL as i32)
    }

    pub fn eval_module(
        &self,
        source: impl AsRef<str>,
        name: impl AsRef<str>,
    ) -> Result<Value, Error> {
        const FLAGS: i32 = (sys::JS_EVAL_TYPE_MODULE | sys::JS_EVAL_FLAG_COMPILE_ONLY) as i32;
        self.eval(source, name, FLAGS)
    }

    pub fn make_bool(&self, value: bool) -> Value {
        Value::from_raw(self.clone(), value::mkval(sys::JS_TAG_BOOL, value as i32))
    }

    pub fn make_int(&self, value: i32) -> Value {
        Value::from_raw(self.clone(), value::mkval(sys::JS_TAG_INT, value))
    }

    pub fn make_float(&self, value: f64) -> Value {
        Value::from_raw(self.clone(), value::new_float64(self.as_raw(), value))
    }

    pub fn make_null(&self) -> Value {
        Value::from_raw(self.clone(), value::mkval(sys::JS_TAG_NULL, 0))
    }

    pub fn make_undefined(&self) -> Value {
        Value::from_raw(self.clone(), value::mkval(sys::JS_TAG_UNDEFINED, 0))
    }

    pub fn make_object(&self) -> Value {
        Value::from_raw(self.clone(), unsafe { sys::JS_NewObject(self.as_raw()) })
    }

    pub fn make_array(&self, values: impl IntoIterator<Item = Value>) -> Value {
        let raws: Vec<sys::JSValue> = values.into_iter().map(Value::into_raw).collect();
        let raw =
            unsafe { sys::JS_NewArrayFrom(self.as_raw(), raws.len() as c_int, raws.as_ptr()) };
        Value::from_raw(self.clone(), raw)
    }

    pub fn make_string(&self, value: impl AsRef<str>) -> Result<Value, Error> {
        let str = value.as_ref();
        let raw = unsafe { sys::JS_NewStringLen(self.as_raw(), str.as_ptr().cast(), str.len()) };
        self.check(Value::from_raw(self.clone(), raw))
    }

    pub fn make_buffer<T: Number + Clone>(&self, data: impl AsRef<[T]>) -> Result<Value, Error> {
        // 由 QuickJS 自己的分配器复制一份：内存归 JS 运行时管理（会跟着 mimalloc / psram 走），
        // 也不用再实现 JSReallocArrayBufferDataFunc 的 realloc 语义（transfer() 会改变长度）。
        let data = data.as_ref();
        let len = std::mem::size_of_val(data);
        let raw =
            unsafe { sys::JS_NewArrayBufferCopy(self.as_raw(), data.as_ptr().cast::<u8>(), len) };
        self.check(Value::from_raw(self.clone(), raw))
    }

    pub(crate) fn check(&self, value: Value) -> Result<Value, Error> {
        if value.tag() == sys::JS_TAG_EXCEPTION {
            if self.runtime().state().interrupt_triggered() {
                // 被 deadline/cancel 中止：清掉 JS 侧待决异常，归一成 Interrupted。
                let _ = self.catch();
                return Err(Error::Interrupted);
            }
            Err(Error::Exception(self.catch()))
        } else {
            Ok(value)
        }
    }

    pub(crate) fn catch(&self) -> Exception {
        let raw = unsafe { sys::JS_GetException(self.as_raw()) };
        let thrown = Value::from_raw(self.clone(), raw);
        let mut exception = exception_of(&thrown);
        let runtime = self.runtime();
        exception.thrown = Some(
            runtime
                .state()
                .keep_thrown(runtime.as_raw(), thrown.into_raw()),
        );
        exception
    }

    /// 模块求值的结果：quickjs-ng 支持模块顶层 await，`JS_EvalFunction` 对模块返回一个 Promise，
    /// 顶层代码抛错、被中断都体现为这个 Promise 被拒绝，而不是返回异常。
    ///
    /// 先跑完已经排队的微任务（顶层 await 的值已就绪时，模块在这里跑完），再看 Promise：
    /// 被拒绝就按 [`Context::check`] 的口径转成 `Interrupted` / `Exception`；
    /// 仍在等待（等计时器等真正的异步结果）不算失败，由调用方拿 `Module::evaluation` 自己等。
    pub(crate) fn settle_evaluation(&self, evaluation: &Value) -> Result<(), Error> {
        let raw = self.as_raw();
        let state = || unsafe { sys::JS_PromiseState(raw, evaluation.raw()) };

        let rt = self.runtime().as_raw();
        while state() == sys::JSPromiseStateEnum_JS_PROMISE_PENDING
            && unsafe { sys::JS_IsJobPending(rt) }
        {
            let mut job_ctx: *mut sys::JSContext = std::ptr::null_mut();
            if unsafe { sys::JS_ExecutePendingJob(rt, &mut job_ctx) } < 0 {
                let job_ctx = unsafe { Context::from_opaque(job_ctx) };
                if self.runtime().state().interrupt_triggered() {
                    if let Some(ctx) = job_ctx {
                        let _ = ctx.catch();
                    }
                    return Err(Error::Interrupted);
                }
                // 别的 Promise 的回调抛的错：本模块的失败会体现在它自己的 Promise 上，
                // 这里照事件循环的做法记一笔
                if let Some(ctx) = job_ctx {
                    log::error!("{}", ctx.catch());
                }
            }
        }

        if state() != sys::JSPromiseStateEnum_JS_PROMISE_REJECTED {
            return Ok(());
        }

        // 原因已经交给调用方，标记为已处理，免得宿主的未处理拒绝追踪再报一次
        unsafe { sys::JS_PromiseMarkAsHandled(raw, evaluation.raw()) };
        if self.runtime().state().interrupt_triggered() {
            return Err(Error::Interrupted);
        }
        let reason = unsafe { sys::JS_PromiseResult(raw, evaluation.raw()) };
        Err(Error::Exception(exception_of(&Value::from_raw(
            self.clone(),
            reason,
        ))))
    }
    /// 把宿主函数的错误交还给 JS：
    /// - JS 自己抛出、还没被别的异常顶掉的，原样重新抛出（保留类型与自定义字段）；
    /// - 执行被中断时抛不可捕获的错误：JS 的 try/catch 拦不住，执行预算不会被绕过；
    /// - 其余错误包成普通 Error。
    pub(crate) fn rethrow(&self, error: Error) -> sys::JSValue {
        let ctx = self.as_raw();
        match error {
            Error::Exception(Exception {
                thrown: Some(id),
                ref message,
                ..
            }) => match self.runtime().state().take_thrown(id) {
                Some(thrown) => unsafe { sys::JS_Throw(ctx, thrown) },
                None => self.throw(message),
            },
            Error::Interrupted => {
                let error = self.error_object("interrupted");
                unsafe {
                    sys::JS_SetUncatchableError(ctx, error);
                    sys::JS_Throw(ctx, error)
                }
            }
            other => self.throw(&other.to_string()),
        }
    }

    fn error_object(&self, message: &str) -> sys::JSValue {
        let ctx = self.as_raw();
        let error = unsafe { sys::JS_NewError(ctx) };
        if let Ok(msg) = self.make_string(message) {
            let atom = value::new_atom(ctx, "message");
            unsafe {
                sys::JS_SetProperty(ctx, error, atom, msg.into_raw());
                value::free_atom(ctx, atom);
            }
        }
        error
    }

    pub(crate) fn throw(&self, message: &str) -> sys::JSValue {
        let error = self.error_object(message);
        unsafe { sys::JS_Throw(self.as_raw(), error) }
    }

    pub(crate) unsafe fn from_opaque(raw: *mut sys::JSContext) -> Option<Context> {
        let opaque = sys::JS_GetContextOpaque(raw);
        if opaque.is_null() {
            return None;
        }

        let weak = Weak::from_raw(opaque as *const ContextInner);
        let upgraded = weak.upgrade().map(Context);
        let _ = Weak::into_raw(weak);

        upgraded
    }

    pub(crate) fn as_raw(&self) -> *mut sys::JSContext {
        self.0.raw
    }
}

#[cfg(feature = "async")]
impl Context {
    pub fn make_promise(&self) -> Result<(Value, Value, Value), Error> {
        let mut args = [value::mkval(sys::JS_TAG_UNDEFINED, 0); 2];
        let raw = unsafe { sys::JS_NewPromiseCapability(self.as_raw(), args.as_mut_ptr()) };

        let promise = self.check(Value::from_raw(self.clone(), raw))?;
        Ok((
            promise,
            Value::from_raw(self.clone(), args[0]),
            Value::from_raw(self.clone(), args[1]),
        ))
    }
}

/// 把一个被抛出的 JS 值（Error 对象或任意值）整理成 [`Exception`]。
fn exception_of(value: &Value) -> Exception {
    let value = value.borrow();

    let field = |key: &str| {
        let v = value.get_property_raw(key);
        if v.tag() == sys::JS_TAG_UNDEFINED || v.tag() == sys::JS_TAG_NULL {
            String::new()
        } else {
            v.borrow().to_string().unwrap_or_default()
        }
    };

    let name = field("name");
    let mut message = field("message");
    let stack = field("stack");

    if name.is_empty() && message.is_empty() {
        message = value.to_string().unwrap_or_default();
    }

    Exception {
        name,
        message,
        stack,
        thrown: None,
    }
}
