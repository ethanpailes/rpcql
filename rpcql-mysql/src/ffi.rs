//! Generic, language-agnostic plan-only C ABI for `rpcql-mysql` (see `include/rpcql_mysql.h`).
//!
//! Host languages execute the resulting `(sql, params)` with their own native MySQL driver,
//! preserving connection pooling, transactions, TLS, and authentication.

use crate::runtime::{MysqlPlanner, check_module_header};
use crate::schema::{
    MYSQL_INTROSPECT_SQL, MysqlColumnInfo, attach_full_schema_hint, verify_module_mysql_schema,
};
use rpcql_core::CompiledModule;
use std::ffi::{CStr, CString, c_char, c_int};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;
use std::sync::OnceLock;

pub struct RpcqlMysqlModule {
    module: CompiledModule,
}

static INTROSPECT_CSTR: OnceLock<CString> = OnceLock::new();

unsafe fn set_out_string(out: *mut *mut c_char, value: String) {
    if out.is_null() {
        return;
    }
    let clean = value.replace('\0', "\\0");
    let cstr = CString::new(clean).unwrap_or_else(|_| CString::new("invalid UTF-8 string").unwrap());
    unsafe {
        *out = cstr.into_raw();
    }
}

unsafe fn read_cstr<'a>(ptr: *const c_char, name: &str) -> Result<&'a str, String> {
    if ptr.is_null() {
        return Err(format!("argument `{name}` must not be null"));
    }
    unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .map_err(|e| format!("argument `{name}` is not valid UTF-8: {e}"))
}

fn ffi_guard(out_err: *mut *mut c_char, f: impl FnOnce() -> Result<(), String>) -> c_int {
    if !out_err.is_null() {
        unsafe {
            *out_err = ptr::null_mut();
        }
    }
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(())) => 0,
        Ok(Err(msg)) => {
            unsafe { set_out_string(out_err, msg) };
            1
        }
        Err(_) => {
            unsafe { set_out_string(out_err, "panic inside rpcql-mysql".to_string()) };
            2
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rpcql_mysql_module_load(
    module_json: *const c_char,
    out_mod: *mut *mut RpcqlMysqlModule,
    out_err: *mut *mut c_char,
) -> c_int {
    ffi_guard(out_err, || {
        if out_mod.is_null() {
            return Err("argument `out_mod` must not be null".to_string());
        }
        unsafe {
            *out_mod = ptr::null_mut();
        }
        let raw = unsafe { read_cstr(module_json, "module_json") }?;
        let module: CompiledModule =
            serde_json::from_str(raw).map_err(|e| format!("failed to parse module JSON: {e}"))?;
        check_module_header(&module).map_err(|e| e.to_string())?;
        let boxed = Box::new(RpcqlMysqlModule { module });
        unsafe {
            *out_mod = Box::into_raw(boxed);
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rpcql_mysql_module_free(loaded: *mut RpcqlMysqlModule) {
    if !loaded.is_null() {
        unsafe {
            drop(Box::from_raw(loaded));
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rpcql_mysql_plan_query_json(
    loaded: *const RpcqlMysqlModule,
    query: *const c_char,
    args_json: *const c_char,
    out_plan_json: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> c_int {
    ffi_guard(out_err, || {
        if out_plan_json.is_null() {
            return Err("argument `out_plan_json` must not be null".to_string());
        }
        unsafe {
            *out_plan_json = ptr::null_mut();
        }
        let loaded =
            unsafe { loaded.as_ref() }.ok_or_else(|| "argument `mod` must not be null".to_string())?;
        let query_name = unsafe { read_cstr(query, "query") }?;
        let args_str = unsafe { read_cstr(args_json, "args_json") }?;
        let parsed: serde_json::Value = serde_json::from_str(args_str)
            .map_err(|e| format!("failed to parse args JSON: {e}"))?;

        let planned = MysqlPlanner::new()
            .plan_query_json(&loaded.module, query_name, &parsed)
            .map_err(|e| e.to_string())?;
        let wire = planned.to_json_wire()?;
        let encoded = serde_json::to_string(&wire)
            .map_err(|e| format!("failed to serialize plan JSON: {e}"))?;
        unsafe { set_out_string(out_plan_json, encoded) };
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rpcql_mysql_plan_query_value_json(
    loaded: *const RpcqlMysqlModule,
    query: *const c_char,
    args_json: *const c_char,
    out_plan_json: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> c_int {
    ffi_guard(out_err, || {
        if out_plan_json.is_null() {
            return Err("argument `out_plan_json` must not be null".to_string());
        }
        unsafe {
            *out_plan_json = ptr::null_mut();
        }
        let loaded = unsafe { loaded.as_ref() }
            .ok_or_else(|| "argument `mod` must not be null".to_string())?;
        let query_name = unsafe { read_cstr(query, "query") }?;
        let args_str = unsafe { read_cstr(args_json, "args_json") }?;
        let parsed: serde_json::Value = serde_json::from_str(args_str)
            .map_err(|e| format!("failed to parse args JSON: {e}"))?;

        let planned = MysqlPlanner::new()
            .plan_query_value_json(&loaded.module, query_name, &parsed)
            .map_err(|e| e.to_string())?;
        let wire = planned.to_json_wire()?;
        let encoded = serde_json::to_string(&wire)
            .map_err(|e| format!("failed to serialize plan JSON: {e}"))?;
        unsafe { set_out_string(out_plan_json, encoded) };
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rpcql_mysql_plan_mod_json(
    loaded: *const RpcqlMysqlModule,
    modify: *const c_char,
    args_json: *const c_char,
    out_plan_json: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> c_int {
    ffi_guard(out_err, || {
        if out_plan_json.is_null() {
            return Err("argument `out_plan_json` must not be null".to_string());
        }
        unsafe {
            *out_plan_json = ptr::null_mut();
        }
        let loaded =
            unsafe { loaded.as_ref() }.ok_or_else(|| "argument `mod` must not be null".to_string())?;
        let mod_name = unsafe { read_cstr(modify, "modify") }?;
        let args_str = unsafe { read_cstr(args_json, "args_json") }?;
        let parsed: serde_json::Value = serde_json::from_str(args_str)
            .map_err(|e| format!("failed to parse args JSON: {e}"))?;

        let planned = MysqlPlanner::new()
            .plan_mod_json(&loaded.module, mod_name, &parsed)
            .map_err(|e| e.to_string())?;
        let encoded = match planned {
            None => "null".to_string(),
            Some(p) => {
                let wire = p.to_json_wire()?;
                serde_json::to_string(&wire)
                    .map_err(|e| format!("failed to serialize plan JSON: {e}"))?
            }
        };
        unsafe { set_out_string(out_plan_json, encoded) };
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rpcql_mysql_verify_schema_json(
    loaded: *const RpcqlMysqlModule,
    columns_json: *const c_char,
    out_err: *mut *mut c_char,
) -> c_int {
    ffi_guard(out_err, || {
        let loaded =
            unsafe { loaded.as_ref() }.ok_or_else(|| "argument `mod` must not be null".to_string())?;
        let cols_str = unsafe { read_cstr(columns_json, "columns_json") }?;
        let cols: Vec<MysqlColumnInfo> = serde_json::from_str(cols_str)
            .map_err(|e| format!("failed to parse columns JSON: {e}"))?;
        if let Err(mut err) = verify_module_mysql_schema(&loaded.module, &cols) {
            attach_full_schema_hint(&mut err, &loaded.module.schema, &cols);
            return Err(err.to_string());
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn rpcql_mysql_introspect_sql() -> *const c_char {
    INTROSPECT_CSTR
        .get_or_init(|| CString::new(MYSQL_INTROSPECT_SQL).expect("static SQL has no NUL"))
        .as_ptr()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rpcql_mysql_string_free(s: *mut c_char) {
    if !s.is_null() {
        unsafe {
            drop(CString::from_raw(s));
        }
    }
}
