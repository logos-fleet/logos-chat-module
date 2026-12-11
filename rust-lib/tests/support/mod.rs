//! chat_module in this process, driven through its exports as a Module Host drives it, with a
//! Runtime Control binding that refuses every route request [G1035]: the binding conform's route
//! refusal row will use (Fable's ruling on it, B2 to B5). `establish_route` is answered at once,
//! on the caller's thread, with the code the test sets.
//!
//! After [`serve_routes`] it gives one ready route instead, whose `subscribe` waits until the test
//! answers it ([`answer_subscribes`]) and whose every operation is recorded ([`route_ops`]): the
//! route's end at a stop (Fable's ruling on a route `subscribe` with no time limit). Every other
//! operation ends the process with a line naming it. The module is one instance per process at a
//! time, so the tests of one file take [`serial`] first.

#![allow(dead_code)] // each suite uses some of it

#[rustfmt::skip]
#[allow(warnings)]
#[path = "../../src/generated/chat_module_types.rs"]
pub mod chat_module_types;

use chat_module as _; // the exports below
use chat_module_types::configuration::chat::Configuration;
use logos_sdk::abi::*;
use logos_sdk::cbor::{self, DecodeOptions, Value};
use logos_sdk::runtime_control::logos::module_configuration::{
    ConfigurationInput, ConfigurationValue, SchemaCommitment,
};
use logos_sdk::runtime_control::logos::runtime::{
    ModuleInstanceAddress, ModuleInstanceId, ModuleName, ModuleProviderAddress, ModuleProviderId,
    RouteId, RuntimeInstanceId,
};
use logos_sdk::runtime_control::logos::runtime_control::{
    EstablishRouteRequest, EstablishRouteResponse, RouteAccess, RouteRecord, RouteState,
};
use logos_sdk::typed::{self, to_cbor, BoundedBytes, BoundedText, Encode, Typed};
use std::ffi::{c_char, c_void, CStr, CString};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

extern "C" {
    fn logos_chat_module_MODULE_init(
        input: *const LogosModuleInitInput,
        out: *mut *mut LogosModuleContext,
    ) -> LogosResult;
    fn logos_chat_module_MODULE_destroy(module: *mut LogosModuleContext);
    fn logos_chat_module_MODULE_dispatch(
        module: *mut LogosModuleContext,
        method: *const c_char,
        params: *const u8,
        params_len: usize,
        out_response: *mut *mut u8,
        out_response_len: *mut usize,
    ) -> LogosResult;
    fn logos_chat_module_MODULE_free(module: *mut LogosModuleContext, ptr: *mut c_void);
}

/// How long a method may take to answer, and `_init` to return.
pub const CALL_DEADLINE: Duration = Duration::from_secs(2);
pub const INIT_DEADLINE: Duration = Duration::from_secs(5);
/// How long `_destroy` may take while the module waits to ask again (the row's check 4).
pub const DESTROY_BOUND: Duration = Duration::from_secs(2);

static SERIAL: Mutex<()> = Mutex::new(());

/// One test of the file at a time: the module and this Runtime are the process's.
pub fn serial() -> MutexGuard<'static, ()> {
    let guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    reset();
    guard
}

// -- the Runtime --------------------------------------------------------------------------------

/// The code `establish_route` is refused with.
static REFUSAL: Mutex<LogosErrorCode> = Mutex::new(LOGOS_ERR_NOT_READY);
/// When each route request came.
static REQUESTS: Mutex<Vec<Instant>> = Mutex::new(Vec::new());
/// Route requests that did not decode as one.
static MALFORMED: AtomicUsize = AtomicUsize::new(0);
/// Calls now inside the binding.
static INSIDE: AtomicUsize = AtomicUsize::new(0);
/// Set once a `_destroy` has returned, until the next `_init`.
static DESTROYED: AtomicBool = AtomicBool::new(false);
/// Calls into the binding, and events published, after `_destroy` returned.
static LATE: AtomicUsize = AtomicUsize::new(0);
/// The events published, by name.
static EVENTS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Whether `establish_route` gives a ready route rather than the refusal.
static SERVE: AtomicBool = AtomicBool::new(false);
/// What the module did with the route it was given, in order: `materialize_route`, then each
/// operation on the handle, with its method or event in brackets.
static ROUTE_OPS: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// The answer every `subscribe` on the route waits for, once the test gives it.
static SUBSCRIBE_ANSWER: Mutex<Option<LogosErrorCode>> = Mutex::new(None);
static SUBSCRIBE_ANSWERED: Condvar = Condvar::new();
/// The route's end handler and its user data, as `observe_end` registered them.
static ROUTE_END: Mutex<Option<(LogosRouteEndHandler, usize)>> = Mutex::new(None);

fn reset() {
    SERVE.store(false, Ordering::SeqCst);
    ROUTE_OPS.lock().unwrap().clear();
    *SUBSCRIBE_ANSWER.lock().unwrap() = None;
    *ROUTE_END.lock().unwrap() = None;
    *REFUSAL.lock().unwrap() = LOGOS_ERR_NOT_READY;
    REQUESTS.lock().unwrap().clear();
    EVENTS.lock().unwrap().clear();
    MALFORMED.store(0, Ordering::SeqCst);
    INSIDE.store(0, Ordering::SeqCst);
    LATE.store(0, Ordering::SeqCst);
    DESTROYED.store(false, Ordering::SeqCst);
}

pub fn refuse_with(code: LogosErrorCode) {
    *REFUSAL.lock().unwrap() = code;
}

/// `establish_route` gives one ready route to `delivery_module` from now on.
pub fn serve_routes() {
    SERVE.store(true, Ordering::SeqCst);
}

/// What the module did with the route, in order.
pub fn route_ops() -> Vec<String> {
    ROUTE_OPS.lock().unwrap().clone()
}

/// Answers every `subscribe` on the route with `code`, the waiting ones and the later ones.
pub fn answer_subscribes(code: LogosErrorCode) {
    *SUBSCRIBE_ANSWER.lock().unwrap() = Some(code);
    SUBSCRIBE_ANSWERED.notify_all();
}

/// Ends the route with `code`, as the Runtime does when it closes it: its end handler runs, on
/// this thread.
pub fn end_route(code: LogosErrorCode) {
    let (handler, user_data) = ROUTE_END.lock().unwrap().expect("the route has an end handler");
    // SAFETY: the handler and user data the module's `observe_end` gave, for a route not
    // released yet.
    unsafe { handler(code, user_data as *mut c_void) };
}

/// When each route request came, in order.
pub fn requests() -> Vec<Instant> {
    REQUESTS.lock().unwrap().clone()
}

pub fn malformed() -> usize {
    MALFORMED.load(Ordering::SeqCst)
}

pub fn inside() -> usize {
    INSIDE.load(Ordering::SeqCst)
}

pub fn late() -> usize {
    LATE.load(Ordering::SeqCst)
}

pub fn events() -> Vec<String> {
    EVENTS.lock().unwrap().clone()
}

pub fn until(what: &str, within: Duration, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + within;
    while !done() {
        assert!(Instant::now() < end, "never: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A contact registry that refuses every connection, so libchat's start fails at once and waits
/// to try again.
pub fn refusing_registry() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}", listener.local_addr().unwrap())
}

fn message(code: LogosErrorCode) -> *const c_char {
    if code == LOGOS_ERR_NOT_AUTHORISED {
        c"the consumer may not establish this route".as_ptr()
    } else {
        c"no selected provider is ready".as_ptr()
    }
}

fn record(op: String) {
    ROUTE_OPS.lock().unwrap().push(op);
}

fn text_arg(arg: *const c_char) -> String {
    if arg.is_null() {
        return String::new();
    }
    // SAFETY: a C string the module passed for this call.
    unsafe { CStr::from_ptr(arg) }.to_string_lossy().into_owned()
}

/// The ready route `establish_route` gives after [`serve_routes`].
fn served_route() -> Vec<u8> {
    to_cbor(&EstablishRouteResponse {
        continuations: Vec::new(),
        partial: false,
        routes: vec![RouteRecord {
            access: RouteAccess { methods: None, publish_events: None, subscribe_events: None },
            consumer: ModuleInstanceAddress {
                module_instance_id: ModuleInstanceId(t("chat_module-1")),
                runtime_instance_id: RuntimeInstanceId(t("stand-in")),
            },
            decision_id: None,
            expected_contract: None,
            expires_at: None,
            failure: None,
            instance: None,
            invocation: None,
            module: ModuleName(t("delivery_module")),
            route: RouteId(t("route-1")),
            state: RouteState::Ready,
            target_provider: ModuleProviderAddress {
                provider: ModuleProviderId(t("delivery_module")),
                runtime_instance_id: None,
            },
        }],
    })
}

struct Inside;

impl Inside {
    fn enter() -> Inside {
        INSIDE.fetch_add(1, Ordering::SeqCst);
        if DESTROYED.load(Ordering::SeqCst) {
            LATE.fetch_add(1, Ordering::SeqCst);
        }
        Inside
    }
}

impl Drop for Inside {
    fn drop(&mut self) {
        INSIDE.fetch_sub(1, Ordering::SeqCst);
    }
}

fn unserved(op: &str) -> ! {
    eprintln!("refusing stand-in: the module called Runtime Control's {op}, which it does not serve");
    std::process::abort()
}

/// `establish_route` refused at once, or given a ready route after [`serve_routes`]; every
/// other method ends the process.
unsafe extern "C" fn rc_call(
    _: *const LogosRuntimeControlBinding,
    method: *const c_char,
    params: *const u8,
    params_len: usize,
    out: *mut *mut u8,
    out_len: *mut usize,
) -> LogosResult {
    let _inside = Inside::enter();
    let invalid = |why: &'static CStr| LogosResult {
        code: LOGOS_ERR_INVALID_PARAMS,
        message: why.as_ptr(),
        detail: std::ptr::null(),
        detail_len: 0,
    };
    if out.is_null() || out_len.is_null() {
        return invalid(c"a null response output");
    }
    out.write(std::ptr::null_mut());
    out_len.write(0);
    let name = if method.is_null() { "" } else { CStr::from_ptr(method).to_str().unwrap_or("") };
    if name != "establish_route" {
        unserved(&format!("call({name})"));
    }
    let bytes = if params.is_null() { &[][..] } else { std::slice::from_raw_parts(params, params_len) };
    if typed::decode::<EstablishRouteRequest>(bytes, false).is_err() {
        MALFORMED.fetch_add(1, Ordering::SeqCst);
        return invalid(c"the request is not an establish_route request");
    }
    REQUESTS.lock().unwrap().push(Instant::now());
    if SERVE.load(Ordering::SeqCst) {
        let response = served_route().into_boxed_slice();
        out_len.write(response.len());
        out.write(Box::into_raw(response).cast());
        return ok();
    }
    let code = *REFUSAL.lock().unwrap();
    LogosResult { code, message: message(code), detail: std::ptr::null(), detail_len: 0 }
}

fn ok() -> LogosResult {
    LogosResult {
        code: LOGOS_OK,
        message: std::ptr::null(),
        detail: std::ptr::null(),
        detail_len: 0,
    }
}

/// Frees the route `establish_route` gave.
unsafe extern "C" fn rc_release_response(
    _: *const LogosRuntimeControlBinding,
    response: *mut u8,
    len: usize,
) {
    if !response.is_null() {
        drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(response, len)));
    }
}
unsafe extern "C" fn rc_subscribe(
    _: *const LogosRuntimeControlBinding,
    _: *const c_char,
    _: Option<LogosEventHandler>,
    _: *mut c_void,
    _: *mut LogosSubscriptionId,
) -> LogosResult {
    unserved("subscribe")
}
unsafe extern "C" fn rc_unsubscribe(
    _: *const LogosRuntimeControlBinding,
    _: LogosSubscriptionId,
) -> LogosResult {
    unserved("unsubscribe")
}
unsafe extern "C" fn rc_materialize(
    _: *const LogosRuntimeControlBinding,
    route_id: *const c_char,
    _: *const [u8; 32],
    _: *const u8,
    _: usize,
    out: *mut LogosRouteHandle,
) -> LogosResult {
    let _inside = Inside::enter();
    if !SERVE.load(Ordering::SeqCst) {
        unserved("materialize_route");
    }
    record(format!("materialize_route({})", text_arg(route_id)));
    out.write(LogosRouteHandle { vtable: &ROUTE_VTABLE, state: std::ptr::dangling_mut() });
    ok()
}
unsafe extern "C" fn rc_connect(
    _: *const LogosRuntimeControlBinding,
    _: *const u8,
    _: usize,
    _: *const [u8; 32],
    _: *mut LogosRuntimeControlBinding,
) -> LogosResult {
    unserved("connect_remote")
}
unsafe extern "C" fn rc_release(_: *mut LogosRuntimeControlBinding) {
    unserved("release")
}
unsafe extern "C" fn rc_prepare(
    _: *const LogosRuntimeControlBinding,
    _: *const c_char,
    _: *const u8,
    _: usize,
    _: *const LogosAsyncOptions,
    _: *const LogosAsyncCallbacks,
    _: *mut LogosAsyncCall,
) -> LogosResult {
    unserved("prepare_call")
}
unsafe extern "C" fn rc_observe(
    _: *const LogosRuntimeControlBinding,
    _: Option<LogosSubscriptionEndHandler>,
    _: *mut c_void,
) -> LogosResult {
    unserved("observe_subscription_end")
}

static RC_VTABLE: LogosRuntimeControlVtable = LogosRuntimeControlVtable {
    abi_version: LOGOS_RUNTIME_CONTROL_VTABLE_ABI_VERSION,
    struct_size: size_of::<LogosRuntimeControlVtable>(),
    call: Some(rc_call),
    release_response: Some(rc_release_response),
    subscribe: Some(rc_subscribe),
    unsubscribe: Some(rc_unsubscribe),
    materialize_route: Some(rc_materialize),
    connect_remote: Some(rc_connect),
    release: Some(rc_release),
    prepare_call: Some(rc_prepare),
    observe_subscription_end: Some(rc_observe),
};

// -- the route to delivery_module ---------------------------------------------------------------

fn path_ended() -> LogosResult {
    LogosResult {
        code: LOGOS_ERR_NOT_READY,
        message: c"the handle's path ended".as_ptr(),
        detail: std::ptr::null(),
        detail_len: 0,
    }
}

unsafe extern "C" fn route_call(
    _: *mut LogosRouteHandle,
    method: *const c_char,
    _: *const u8,
    _: usize,
    _: *mut *mut u8,
    _: *mut usize,
) -> LogosResult {
    let _inside = Inside::enter();
    record(format!("call({})", text_arg(method)));
    path_ended()
}

unsafe extern "C" fn route_release_response(_: *mut LogosRouteHandle, _: *mut u8, _: usize) {
    let _inside = Inside::enter();
    record("release_response".into());
}

/// Waits for the test's answer, then gives it.
unsafe extern "C" fn route_subscribe(
    _: *mut LogosRouteHandle,
    event: *const c_char,
    _: Option<LogosEventHandler>,
    _: *mut c_void,
    _: *mut LogosSubscriptionId,
) -> LogosResult {
    let _inside = Inside::enter();
    record(format!("subscribe({})", text_arg(event)));
    let mut answer = SUBSCRIBE_ANSWER.lock().unwrap();
    while answer.is_none() {
        answer = SUBSCRIBE_ANSWERED.wait(answer).unwrap();
    }
    let code = answer.expect("answered");
    let message = if code == LOGOS_ERR_NOT_READY {
        c"the handle's path ended".as_ptr()
    } else {
        c"the subscription was refused".as_ptr()
    };
    LogosResult { code, message, detail: std::ptr::null(), detail_len: 0 }
}

unsafe extern "C" fn route_unsubscribe(
    _: *mut LogosRouteHandle,
    id: LogosSubscriptionId,
) -> LogosResult {
    let _inside = Inside::enter();
    record(format!("unsubscribe({id})"));
    ok()
}

unsafe extern "C" fn route_release(_: *mut LogosRouteHandle) {
    let _inside = Inside::enter();
    *ROUTE_END.lock().unwrap() = None;
    record("release".into());
}

unsafe extern "C" fn route_prepare(
    _: *mut LogosRouteHandle,
    method: *const c_char,
    _: *const u8,
    _: usize,
    _: *const LogosAsyncOptions,
    _: *const LogosAsyncCallbacks,
    _: *mut LogosAsyncCall,
) -> LogosResult {
    let _inside = Inside::enter();
    record(format!("prepare_call({})", text_arg(method)));
    path_ended()
}

unsafe extern "C" fn route_observe_end(
    _: *mut LogosRouteHandle,
    handler: Option<LogosRouteEndHandler>,
    user_data: *mut c_void,
) -> LogosResult {
    let _inside = Inside::enter();
    *ROUTE_END.lock().unwrap() = handler.map(|handler| (handler, user_data as usize));
    record("observe_end".into());
    ok()
}

unsafe extern "C" fn route_observe_subscription_end(
    _: *mut LogosRouteHandle,
    _: Option<LogosSubscriptionEndHandler>,
    _: *mut c_void,
) -> LogosResult {
    let _inside = Inside::enter();
    record("observe_subscription_end".into());
    ok()
}

static ROUTE_VTABLE: LogosRouteVtable = LogosRouteVtable {
    abi_version: LOGOS_ROUTE_VTABLE_ABI_VERSION,
    struct_size: size_of::<LogosRouteVtable>(),
    call: Some(route_call),
    release_response: Some(route_release_response),
    subscribe: Some(route_subscribe),
    unsubscribe: Some(route_unsubscribe),
    release: Some(route_release),
    prepare_call: Some(route_prepare),
    observe_end: Some(route_observe_end),
    observe_subscription_end: Some(route_observe_subscription_end),
};

unsafe extern "C" fn publish(
    _: *mut c_void,
    name: *const c_char,
    _: *const u8,
    _: usize,
) -> LogosErrorCode {
    if DESTROYED.load(Ordering::SeqCst) {
        LATE.fetch_add(1, Ordering::SeqCst);
    }
    EVENTS.lock().unwrap().push(CStr::from_ptr(name).to_string_lossy().into_owned());
    LOGOS_OK
}

unsafe extern "C" fn no_current(_: *mut c_void) -> *const LogosInvocationContext {
    std::ptr::null()
}

// -- the module ---------------------------------------------------------------------------------

/// What `_init` gave: a context, or the refusal's message.
pub enum Init {
    Live(Module),
    Refused(LogosErrorCode, String),
}

pub struct Module(*mut LogosModuleContext);

// SAFETY: the context is the module's to share across threads, as a Runtime does.
unsafe impl Send for Module {}
unsafe impl Sync for Module {}

/// `_MODULE_init` on `state_dir`, with `registry` as the contact registry.
pub fn init(state_dir: &std::path::Path, registry: &str) -> Init {
    let value = to_cbor(&Configuration {
        contact_registry_url: Some(BoundedText::new(registry).unwrap()),
        log_level: None,
    });
    let roots = &chat_module_types::configuration::ROOTS;
    let configuration = to_cbor(&ConfigurationInput {
        schema_commitment: SchemaCommitment {
            schema_root: roots.schema_root,
            schema_subtree_root: roots.subtree_root,
        },
        value: ConfigurationValue(BoundedBytes::new(value).unwrap()),
        value_revision: 1,
    });
    let control: &'static LogosRuntimeControlBinding = Box::leak(Box::new(
        LogosRuntimeControlBinding { vtable: &RC_VTABLE, state: std::ptr::dangling_mut() },
    ));
    let dir = CString::new(state_dir.to_str().unwrap()).unwrap();
    let input = LogosModuleInitInput {
        abi_version: LOGOS_MODULE_INIT_ABI_VERSION,
        struct_size: size_of::<LogosModuleInitInput>(),
        runtime_control: control,
        publish_user_data: std::ptr::null_mut(),
        publish: Some(publish),
        state_dir: dir.as_ptr(),
        configuration_cbor: configuration.as_ptr(),
        configuration_cbor_len: configuration.len(),
        invocation_access: LogosInvocationAccess {
            state: std::ptr::dangling_mut(),
            current: Some(no_current),
        },
    };
    DESTROYED.store(false, Ordering::SeqCst);
    let mut context = std::ptr::null_mut();
    // SAFETY: a valid initialization input, and an output slot.
    let r = unsafe { logos_chat_module_MODULE_init(&input, &mut context) };
    if r.code == LOGOS_OK {
        assert!(!context.is_null(), "an OK _init gave a null context");
        Init::Live(Module(context))
    } else {
        assert!(context.is_null(), "a refused _init gave a context");
        Init::Refused(r.code, text(r.message))
    }
}

fn text(message: *const c_char) -> String {
    if message.is_null() {
        return String::new();
    }
    // SAFETY: a result's message is a C string that lives until the next call on this thread.
    unsafe { CStr::from_ptr(message) }.to_string_lossy().into_owned()
}

/// One answer of `_MODULE_dispatch`.
pub struct Answer {
    pub code: LogosErrorCode,
    pub message: String,
    pub took: Duration,
    pub response: Vec<u8>,
}

impl Answer {
    /// The response as the method's declared response type: OK, and in time.
    pub fn declared<T: Typed>(&self, method: &str, marked: bool) -> T {
        assert_eq!(self.code, LOGOS_OK, "{method}: {}", self.message);
        assert!(self.took < CALL_DEADLINE, "{method} took {:?}", self.took);
        typed::decode::<T>(&self.response, marked)
            .unwrap_or_else(|e| panic!("{method}'s response is not its declared one: {e}"))
    }

    /// The response's top-level value.
    pub fn value(&self) -> Value {
        cbor::decode(&self.response, &DecodeOptions::PAYLOAD).unwrap()
    }
}

impl Module {
    /// `method` (bare) with `request`.
    pub fn call(&self, method: &str, request: &impl Encode) -> Answer {
        let params = to_cbor(request);
        let name = CString::new(method).unwrap();
        let (mut out, mut out_len) = (std::ptr::null_mut(), 0usize);
        let began = Instant::now();
        // SAFETY: a live context, a C string, a buffer and two output slots.
        let r = unsafe {
            logos_chat_module_MODULE_dispatch(
                self.0,
                name.as_ptr(),
                params.as_ptr(),
                params.len(),
                &mut out,
                &mut out_len,
            )
        };
        let took = began.elapsed();
        let message = text(r.message);
        let response = if out.is_null() {
            Vec::new()
        } else {
            // SAFETY: the module's response buffer, freed by the module once copied.
            unsafe {
                let copy = std::slice::from_raw_parts(out, out_len).to_vec();
                logos_chat_module_MODULE_free(self.0, out.cast());
                copy
            }
        };
        Answer { code: r.code, message, took, response }
    }

    /// `_MODULE_destroy`: how long it took. Checks the row's check 5's first half on return:
    /// nothing of the module is inside the binding.
    pub fn destroy(self) -> Duration {
        let began = Instant::now();
        // SAFETY: a live context, destroyed once.
        unsafe { logos_chat_module_MODULE_destroy(self.0) };
        let took = began.elapsed();
        DESTROYED.store(true, Ordering::SeqCst);
        assert_eq!(inside(), 0, "a call was inside the binding when _destroy returned");
        took
    }
}

/// A bounded text for a request.
pub fn t<const MIN: u64, const MAX: u64>(s: &str) -> BoundedText<MIN, MAX> {
    BoundedText::new(s).unwrap()
}
