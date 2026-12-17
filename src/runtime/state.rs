#[cfg(feature = "async")]
use crate::runtime::event_loop::AsyncState;
use quickjs_sys as sys;
#[cfg(feature = "async")]
use std::cell::Cell;
use std::{
    any::TypeId,
    cell::RefCell,
    collections::HashMap,
    ffi::c_void,
    os::raw::c_int,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

pub(crate) struct RuntimeState {
    claxxs: RefCell<HashMap<TypeId, sys::JSClassID>>,
    /// 最近一次被 Rust 接住的 JS 异常原值与它的编号。只留一个：宿主函数把错误原样往回传时
    /// 中间不会再接住别的异常；真被顶掉了，回抛退回成普通 Error，不会抛错值。
    /// 存原始 JSValue 而不是 `Value`：`Value` 持有运行时，放在这里会成环。
    thrown: RefCell<Option<(u64, sys::JSValue)>>,
    thrown_seq: std::cell::Cell<u64>,
    interrupt: Arc<InterruptState>,
    #[cfg(feature = "async")]
    async_state: Cell<*const AsyncState>,
}

impl RuntimeState {
    pub(crate) fn new() -> Self {
        RuntimeState {
            claxxs: RefCell::new(HashMap::new()),
            thrown: RefCell::new(None),
            thrown_seq: std::cell::Cell::new(0),
            interrupt: Arc::new(InterruptState::new()),
            #[cfg(feature = "async")]
            async_state: Cell::new(std::ptr::null()),
        }
    }

    pub(crate) fn claxxs(&self) -> &RefCell<HashMap<TypeId, sys::JSClassID>> {
        &self.claxxs
    }

    pub(crate) fn interrupt(&self, timeout: Option<Duration>) -> Interrupt {
        self.interrupt.renew(timeout);
        Interrupt(self.interrupt.clone())
    }

    /// 收下一个异常原值（接管它的引用），返回编号。之前收着的那个释放掉。
    pub(crate) fn keep_thrown(&self, rt: *mut sys::JSRuntime, value: sys::JSValue) -> u64 {
        let id = self.thrown_seq.get().wrapping_add(1);
        self.thrown_seq.set(id);
        if let Some((_, old)) = self.thrown.replace(Some((id, value))) {
            unsafe { sys::JS_FreeValueRT(rt, old) };
        }
        id
    }

    /// 按编号取回异常原值（交出引用）。被顶掉了就是 `None`。
    pub(crate) fn take_thrown(&self, id: u64) -> Option<sys::JSValue> {
        let mut slot = self.thrown.borrow_mut();
        match *slot {
            Some((kept, value)) if kept == id => {
                *slot = None;
                Some(value)
            }
            _ => None,
        }
    }

    /// 运行时释放前调用：放掉还收着的异常原值。
    pub(crate) fn release_thrown(&self, rt: *mut sys::JSRuntime) {
        if let Some((_, value)) = self.thrown.borrow_mut().take() {
            unsafe { sys::JS_FreeValueRT(rt, value) };
        }
    }

    pub(crate) fn interrupt_triggered(&self) -> bool {
        self.interrupt.triggered()
    }

    #[cfg(feature = "async")]
    pub(crate) fn enter_async(&self, state: &AsyncState) {
        assert!(
            self.async_state.get().is_null(),
            "nested run_until/run is not supported"
        );
        self.async_state.set(state as *const AsyncState);
    }

    #[cfg(feature = "async")]
    pub(crate) fn exit_async(&self) {
        self.async_state.set(std::ptr::null());
    }

    #[cfg(feature = "async")]
    pub(crate) fn async_state(&self) -> Option<&AsyncState> {
        unsafe { self.async_state.get().as_ref() }
    }
}

pub(crate) unsafe extern "C" fn interrupt_handler(
    _ctx: *mut sys::JSContext,
    opaque: *mut c_void,
) -> c_int {
    let state = unsafe { &*(opaque as *const RuntimeState) };
    state.interrupt.triggered() as c_int
}

/// 截止时间（相对 origin 的纳秒，0 表示没有）。
/// 有 64 位原子量的平台用 `AtomicU64`；xtensa（ESP32）等没有的平台退回 `Mutex<u64>`。
#[cfg(target_has_atomic = "64")]
struct Deadline(std::sync::atomic::AtomicU64);

#[cfg(target_has_atomic = "64")]
impl Deadline {
    fn new(v: u64) -> Self {
        Self(std::sync::atomic::AtomicU64::new(v))
    }
    fn load(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
    fn store(&self, v: u64) {
        self.0.store(v, Ordering::Relaxed);
    }
}

#[cfg(not(target_has_atomic = "64"))]
struct Deadline(std::sync::Mutex<u64>);

#[cfg(not(target_has_atomic = "64"))]
impl Deadline {
    fn new(v: u64) -> Self {
        Self(std::sync::Mutex::new(v))
    }
    fn load(&self) -> u64 {
        *self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn store(&self, v: u64) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = v;
    }
}

struct InterruptState {
    cancelled: AtomicBool,
    origin: Instant,
    deadline: Deadline,
}

impl InterruptState {
    fn new() -> Self {
        InterruptState {
            cancelled: AtomicBool::new(false),
            deadline: Deadline::new(0),
            origin: Instant::now(),
        }
    }

    fn renew(&self, timeout: Option<Duration>) {
        self.cancelled.store(false, Ordering::Relaxed);
        let deadline = match timeout {
            Some(d) => (self.origin.elapsed().saturating_add(d).as_nanos() as u64).max(1),
            None => 0,
        };
        self.deadline.store(deadline);
    }

    fn clear(&self) {
        self.deadline.store(0);
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    fn triggered(&self) -> bool {
        if self.cancelled.load(Ordering::Relaxed) {
            return true;
        }
        let deadline = self.deadline.load();
        deadline != 0 && self.origin.elapsed().as_nanos() as u64 >= deadline
    }
}

pub struct Interrupt(Arc<InterruptState>);

impl Interrupt {
    pub fn cancel(&self) {
        self.0.cancel();
    }
}

impl Drop for Interrupt {
    fn drop(&mut self) {
        self.0.clear();
    }
}
