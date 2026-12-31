//! Generic, language-agnostic C ABI for `rpcql-sqlite` (see `include/rpcql_sqlite.h`).
//!
//! Arguments are passed as a positional JSON array using the same externally-tagged representation
//! as `rpcql-pg` (and `serde`). Rows are returned as a JSON array of objects, with `blob` values
//! encoded as standard base64 (decoding accepts either base64 or `\x<hex>`).

use crate::dialect::introspect_connection;
use crate::runtime::{SqliteRow, SqliteRunner, SqliteScalar};
use rpcql_core::{CompiledModule, EnumVariantKind, Type, FORMAT_VERSION};
use rpcql_interp::{EnumPayload, Value};
use std::collections::{BTreeMap, HashSet};
use std::ffi::{c_char, c_int, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;

pub struct RpcqlSqliteDb {
    conn: rusqlite::Connection,
    verified_hashes: HashSet<String>,
}

pub struct RpcqlSqliteModule {
    module: CompiledModule,
    content_hash: String,
}

impl RpcqlSqliteDb {
    fn ensure_verified(&mut self, loaded: &RpcqlSqliteModule) -> Result<(), String> {
        if self.verified_hashes.contains(&loaded.content_hash) {
            return Ok(());
        }
        let actual = introspect_connection(&self.conn).map_err(|e| e.to_string())?;
        loaded
            .module
            .referenced_schema
            .verify_against(&actual)
            .map_err(|e| e.to_string())?;
        self.verified_hashes.insert(loaded.content_hash.clone());
        Ok(())
    }
}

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
            unsafe { set_out_string(out_err, "panic inside rpcql-sqlite".to_string()) };
            2
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rpcql_sqlite_open(
    path: *const c_char,
    out_db: *mut *mut RpcqlSqliteDb,
    out_err: *mut *mut c_char,
) -> c_int {
    ffi_guard(out_err, || {
        if out_db.is_null() {
            return Err("argument `out_db` must not be null".to_string());
        }
        unsafe {
            *out_db = ptr::null_mut();
        }
        let path_str = unsafe { read_cstr(path, "path") }?;
        let conn = if path_str == ":memory:" {
            rusqlite::Connection::open_in_memory()
        } else {
            rusqlite::Connection::open(path_str)
        }
        .map_err(|e| format!("failed to open sqlite database `{path_str}`: {e}"))?;
        let boxed = Box::new(RpcqlSqliteDb {
            conn,
            verified_hashes: HashSet::new(),
        });
        unsafe {
            *out_db = Box::into_raw(boxed);
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rpcql_sqlite_close(db: *mut RpcqlSqliteDb) {
    if !db.is_null() {
        unsafe {
            drop(Box::from_raw(db));
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rpcql_sqlite_exec_batch(
    db: *mut RpcqlSqliteDb,
    sql: *const c_char,
    out_err: *mut *mut c_char,
) -> c_int {
    ffi_guard(out_err, || {
        let db = unsafe { db.as_mut() }.ok_or_else(|| "argument `db` must not be null".to_string())?;
        let sql_str = unsafe { read_cstr(sql, "sql") }?;
        db.conn
            .execute_batch(sql_str)
            .map_err(|e| format!("sqlite error: {e}"))
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rpcql_sqlite_module_load(
    module_json: *const c_char,
    out_mod: *mut *mut RpcqlSqliteModule,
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
        if module.format_version != FORMAT_VERSION {
            return Err(format!(
                "module format_version {} does not match runtime {FORMAT_VERSION}",
                module.format_version
            ));
        }
        if module.dialect != "sqlite" {
            return Err(format!(
                "module targets dialect `{}`, expected `sqlite`",
                module.dialect
            ));
        }
        let content_hash = module
            .content_hash()
            .map_err(|e| format!("failed to hash module: {e}"))?;
        let boxed = Box::new(RpcqlSqliteModule {
            module,
            content_hash,
        });
        unsafe {
            *out_mod = Box::into_raw(boxed);
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rpcql_sqlite_module_free(loaded: *mut RpcqlSqliteModule) {
    if !loaded.is_null() {
        unsafe {
            drop(Box::from_raw(loaded));
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rpcql_sqlite_query_json(
    db: *mut RpcqlSqliteDb,
    loaded: *const RpcqlSqliteModule,
    query: *const c_char,
    args_json: *const c_char,
    out_rows_json: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> c_int {
    ffi_guard(out_err, || {
        if out_rows_json.is_null() {
            return Err("argument `out_rows_json` must not be null".to_string());
        }
        unsafe {
            *out_rows_json = ptr::null_mut();
        }
        let db = unsafe { db.as_mut() }.ok_or_else(|| "argument `db` must not be null".to_string())?;
        let loaded =
            unsafe { loaded.as_ref() }.ok_or_else(|| "argument `mod` must not be null".to_string())?;
        let query_name = unsafe { read_cstr(query, "query") }?;
        let args_str = unsafe { read_cstr(args_json, "args_json") }?;

        db.ensure_verified(loaded)?;
        let q = loaded
            .module
            .queries
            .iter()
            .find(|item| item.name == query_name)
            .ok_or_else(|| format!("unknown query `{query_name}`"))?;
        let parsed: serde_json::Value = serde_json::from_str(args_str)
            .map_err(|e| format!("failed to parse args JSON: {e}"))?;
        let args = decode_args_json(&loaded.module, "query", &q.name, &q.named_params, &parsed)?;

        let runner = SqliteRunner::new(&db.conn);
        runner.mark_verified_hash(&loaded.content_hash);
        let rows = runner
            .execute(&loaded.module, query_name, args)
            .map_err(|e| e.to_string())?;
        let encoded = encode_rows_json(&rows)?;
        unsafe { set_out_string(out_rows_json, encoded) };
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rpcql_sqlite_query_value_json(
    db: *mut RpcqlSqliteDb,
    loaded: *const RpcqlSqliteModule,
    query: *const c_char,
    args_json: *const c_char,
    out_value_json: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> c_int {
    ffi_guard(out_err, || {
        if out_value_json.is_null() {
            return Err("argument `out_value_json` must not be null".to_string());
        }
        unsafe {
            *out_value_json = ptr::null_mut();
        }
        let db = unsafe { db.as_mut() }
            .ok_or_else(|| "argument `db` must not be null".to_string())?;
        let loaded = unsafe { loaded.as_ref() }
            .ok_or_else(|| "argument `mod` must not be null".to_string())?;
        let query_name = unsafe { read_cstr(query, "query") }?;
        let args_str = unsafe { read_cstr(args_json, "args_json") }?;

        db.ensure_verified(loaded)?;
        let q = loaded
            .module
            .queries
            .iter()
            .find(|item| item.name == query_name)
            .ok_or_else(|| format!("unknown query `{query_name}`"))?;
        let parsed: serde_json::Value = serde_json::from_str(args_str)
            .map_err(|e| format!("failed to parse args JSON: {e}"))?;
        let args = decode_args_json(&loaded.module, "query", &q.name, &q.named_params, &parsed)?;

        let runner = SqliteRunner::new(&db.conn);
        runner.mark_verified_hash(&loaded.content_hash);
        let value = runner
            .execute_value(&loaded.module, query_name, args)
            .map_err(|e| e.to_string())?;
        let encoded = serde_json::to_string(&value)
            .map_err(|e| format!("failed to serialize query value JSON: {e}"))?;
        unsafe { set_out_string(out_value_json, encoded) };
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rpcql_sqlite_mod_count_json(
    db: *mut RpcqlSqliteDb,
    loaded: *const RpcqlSqliteModule,
    modify: *const c_char,
    args_json: *const c_char,
    out_count: *mut i64,
    out_err: *mut *mut c_char,
) -> c_int {
    ffi_guard(out_err, || {
        if out_count.is_null() {
            return Err("argument `out_count` must not be null".to_string());
        }
        let db = unsafe { db.as_mut() }.ok_or_else(|| "argument `db` must not be null".to_string())?;
        let loaded =
            unsafe { loaded.as_ref() }.ok_or_else(|| "argument `mod` must not be null".to_string())?;
        let mod_name = unsafe { read_cstr(modify, "modify") }?;
        let args_str = unsafe { read_cstr(args_json, "args_json") }?;

        db.ensure_verified(loaded)?;
        let m = loaded
            .module
            .modifications
            .iter()
            .find(|item| item.name == mod_name)
            .ok_or_else(|| format!("unknown modify `{mod_name}`"))?;
        let parsed: serde_json::Value = serde_json::from_str(args_str)
            .map_err(|e| format!("failed to parse args JSON: {e}"))?;
        let args = decode_args_json(&loaded.module, "modify", &m.name, &m.named_params, &parsed)?;

        let runner = SqliteRunner::new(&db.conn);
        runner.mark_verified_hash(&loaded.content_hash);
        let count = runner
            .execute_mod_count(&loaded.module, mod_name, args)
            .map_err(|e| e.to_string())?;
        unsafe {
            *out_count = count;
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rpcql_sqlite_mod_rows_json(
    db: *mut RpcqlSqliteDb,
    loaded: *const RpcqlSqliteModule,
    modify: *const c_char,
    args_json: *const c_char,
    out_rows_json: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> c_int {
    ffi_guard(out_err, || {
        if out_rows_json.is_null() {
            return Err("argument `out_rows_json` must not be null".to_string());
        }
        unsafe {
            *out_rows_json = ptr::null_mut();
        }
        let db = unsafe { db.as_mut() }.ok_or_else(|| "argument `db` must not be null".to_string())?;
        let loaded =
            unsafe { loaded.as_ref() }.ok_or_else(|| "argument `mod` must not be null".to_string())?;
        let mod_name = unsafe { read_cstr(modify, "modify") }?;
        let args_str = unsafe { read_cstr(args_json, "args_json") }?;

        db.ensure_verified(loaded)?;
        let m = loaded
            .module
            .modifications
            .iter()
            .find(|item| item.name == mod_name)
            .ok_or_else(|| format!("unknown modify `{mod_name}`"))?;
        let parsed: serde_json::Value = serde_json::from_str(args_str)
            .map_err(|e| format!("failed to parse args JSON: {e}"))?;
        let args = decode_args_json(&loaded.module, "modify", &m.name, &m.named_params, &parsed)?;

        let runner = SqliteRunner::new(&db.conn);
        runner.mark_verified_hash(&loaded.content_hash);
        let rows = runner
            .execute_mod_rows(&loaded.module, mod_name, args)
            .map_err(|e| e.to_string())?;
        let encoded = encode_rows_json(&rows)?;
        unsafe { set_out_string(out_rows_json, encoded) };
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rpcql_sqlite_string_free(s: *mut c_char) {
    if !s.is_null() {
        unsafe {
            drop(CString::from_raw(s));
        }
    }
}

pub fn decode_args_json(
    module: &CompiledModule,
    kind: &str,
    name: &str,
    named_params: &[(String, Type)],
    json: &serde_json::Value,
) -> Result<Vec<Value<SqliteScalar>>, String> {
    let arr = json
        .as_array()
        .ok_or_else(|| "expected JSON array of positional arguments".to_string())?;
    if arr.len() != named_params.len() {
        return Err(format!(
            "{kind} `{name}` expects {} argument(s), found {}",
            named_params.len(),
            arr.len()
        ));
    }
    named_params
        .iter()
        .zip(arr.iter())
        .map(|((_, ty), jv)| decode_value_json(module, ty, jv))
        .collect()
}

fn decode_value_json(
    module: &CompiledModule,
    ty: &Type,
    jv: &serde_json::Value,
) -> Result<Value<SqliteScalar>, String> {
    if jv.is_null() {
        return match ty {
            Type::Maybe(_) => Ok(Value::Unknown),
            Type::Unit => Ok(Value::Unit),
            Type::List(_) => Ok(Value::List(Vec::new())),
            other => Err(format!("unexpected null for non-nullable type `{other}`")),
        };
    }
    match ty {
        Type::Maybe(inner) => decode_value_json(module, inner, jv),
        Type::Unit => Ok(Value::Unit),
        Type::Scalar(s) => {
            let scalar = match s.as_str() {
                "bool" => SqliteScalar::Bool(
                    jv.as_bool()
                        .ok_or_else(|| format!("expected bool, got {jv}"))?,
                ),
                "int" => SqliteScalar::Int(
                    jv.as_i64()
                        .ok_or_else(|| format!("expected int, got {jv}"))?,
                ),
                "real" => SqliteScalar::Real(
                    jv.as_f64()
                        .ok_or_else(|| format!("expected real, got {jv}"))?,
                ),
                "text" => SqliteScalar::Text(
                    jv.as_str()
                        .ok_or_else(|| format!("expected text string, got {jv}"))?
                        .to_string(),
                ),
                "blob" => {
                    let s = jv
                        .as_str()
                        .ok_or_else(|| format!("expected base64 or \\x hex string for blob, got {jv}"))?;
                    if let Some(hex) = s.strip_prefix("\\x") {
                        SqliteScalar::Blob(decode_hex(hex)?)
                    } else {
                        SqliteScalar::Blob(decode_base64(s)?)
                    }
                }
                other => return Err(format!("unsupported SQLite scalar type `{other}`")),
            };
            Ok(Value::Scalar(scalar))
        }
        Type::List(inner) => {
            let arr = jv
                .as_array()
                .ok_or_else(|| format!("expected JSON array for `{ty}`"))?;
            let items = arr
                .iter()
                .map(|it| decode_value_json(module, inner, it))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Value::List(items))
        }
        Type::Tuple(ts) => {
            let arr = jv
                .as_array()
                .ok_or_else(|| format!("expected JSON array for tuple `{ty}`"))?;
            if arr.len() != ts.len() {
                return Err(format!(
                    "expected {}-element array for `{ty}`, found {}",
                    ts.len(),
                    arr.len()
                ));
            }
            let items = ts
                .iter()
                .zip(arr.iter())
                .map(|(t, it)| decode_value_json(module, t, it))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Value::Tuple(items))
        }
        Type::Struct { id, name, args } => {
            let obj = jv
                .as_object()
                .ok_or_else(|| format!("expected JSON object for struct `{name}`"))?;
            let def = module
                .structs
                .iter()
                .find(|s| s.id == *id)
                .ok_or_else(|| format!("missing struct definition `{name}`"))?;
            let mut fields = BTreeMap::new();
            for f in &def.fields {
                let fty = f.ty.substitute(args);
                let val = match obj.get(&f.name) {
                    Some(fv) => decode_value_json(module, &fty, fv)?,
                    None if fty.is_maybe() => Value::Unknown,
                    None => {
                        return Err(format!(
                            "missing required field `{}` in struct `{name}`",
                            f.name
                        ));
                    }
                };
                fields.insert(f.name.clone(), val);
            }
            Ok(Value::Struct {
                struct_id: *id,
                fields,
            })
        }
        Type::Enum { id, name, args } => {
            let def = module
                .enums
                .iter()
                .find(|e| e.id == *id)
                .ok_or_else(|| format!("missing enum definition `{name}`"))?;
            if let Some(vname) = jv.as_str() {
                let var = def
                    .variants
                    .iter()
                    .find(|v| v.name == vname)
                    .ok_or_else(|| format!("unknown variant `{vname}` on enum `{name}`"))?;
                if !matches!(var.kind, EnumVariantKind::Unit) {
                    return Err(format!("variant `{name}::{vname}` requires a payload"));
                }
                return Ok(Value::Enum {
                    enum_id: *id,
                    variant: vname.to_string(),
                    payload: EnumPayload::Unit,
                });
            }
            let obj = jv
                .as_object()
                .filter(|o| o.len() == 1)
                .ok_or_else(|| format!("expected tagged JSON object or string for enum `{name}`"))?;
            let (vname, payload_jv) = obj.iter().next().unwrap();
            let var = def
                .variants
                .iter()
                .find(|v| v.name == *vname)
                .ok_or_else(|| format!("unknown variant `{vname}` on enum `{name}`"))?;
            let payload = match &var.kind {
                EnumVariantKind::Unit => EnumPayload::Unit,
                EnumVariantKind::Tuple(ts) if ts.len() == 1 => {
                    let t = ts[0].substitute(args);
                    EnumPayload::Tuple(vec![decode_value_json(module, &t, payload_jv)?])
                }
                EnumVariantKind::Tuple(ts) => {
                    let arr = payload_jv.as_array().ok_or_else(|| {
                        format!("expected JSON array for `{name}::{vname}` tuple payload")
                    })?;
                    if arr.len() != ts.len() {
                        return Err(format!(
                            "variant `{name}::{vname}` expects {} payload item(s), found {}",
                            ts.len(),
                            arr.len()
                        ));
                    }
                    let items = ts
                        .iter()
                        .zip(arr.iter())
                        .map(|(t, it)| decode_value_json(module, &t.substitute(args), it))
                        .collect::<Result<Vec<_>, _>>()?;
                    EnumPayload::Tuple(items)
                }
                EnumVariantKind::Struct(fs) => {
                    let fobj = payload_jv.as_object().ok_or_else(|| {
                        format!("expected JSON object for `{name}::{vname}` struct payload")
                    })?;
                    let mut map = BTreeMap::new();
                    for f in fs {
                        let fty = f.ty.substitute(args);
                        let val = match fobj.get(&f.name) {
                            Some(fv) => decode_value_json(module, &fty, fv)?,
                            None if fty.is_maybe() => Value::Unknown,
                            None => {
                                return Err(format!(
                                    "missing required field `{}` in `{name}::{vname}`",
                                    f.name
                                ));
                            }
                        };
                        map.insert(f.name.clone(), val);
                    }
                    EnumPayload::Struct(map)
                }
            };
            Ok(Value::Enum {
                enum_id: *id,
                variant: vname.clone(),
                payload,
            })
        }
        other => Err(format!("unsupported RPC argument type `{other}`")),
    }
}

fn encode_rows_json(rows: &[SqliteRow]) -> Result<String, String> {
    let mut arr = Vec::with_capacity(rows.len());
    for row in rows {
        let mut obj = serde_json::Map::with_capacity(row.len());
        for (k, v) in row {
            let jv = match v {
                Value::Unknown => serde_json::Value::Null,
                Value::Scalar(SqliteScalar::Bool(b)) => serde_json::Value::Bool(*b),
                Value::Scalar(SqliteScalar::Int(i)) => serde_json::Value::Number((*i).into()),
                Value::Scalar(SqliteScalar::Real(f)) => serde_json::Number::from_f64(*f)
                    .map(serde_json::Value::Number)
                    .ok_or_else(|| format!("cannot encode non-finite float `{f}` as JSON"))?,
                Value::Scalar(SqliteScalar::Text(t)) => serde_json::Value::String(t.clone()),
                Value::Scalar(SqliteScalar::Blob(b)) => serde_json::Value::String(encode_base64(b)),
                other => return Err(format!("unexpected row value {other:?}")),
            };
            obj.insert(k.clone(), jv);
        }
        arr.push(serde_json::Value::Object(obj));
    }
    serde_json::to_string(&arr).map_err(|e| format!("failed to serialize rows JSON: {e}"))
}

fn decode_hex(hex: &str) -> Result<Vec<u8>, String> {
    if !hex.len().is_multiple_of(2) {
        return Err("odd-length hex string".to_string());
    }
    let bytes = hex.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Result<u8, String> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(format!("invalid hex byte 0x{b:02x}")),
    }
}

const B64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub(crate) fn encode_base64(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(B64_TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    let clean: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if !clean.len().is_multiple_of(4) {
        return Err("invalid base64 length".to_string());
    }
    let mut out = Vec::with_capacity(clean.len() / 4 * 3);
    let mut seen_pad = false;
    for chunk in clean.chunks_exact(4) {
        if seen_pad {
            return Err("invalid base64 padding".to_string());
        }
        let mut vals = [0u8; 4];
        let mut pad = 0usize;
        for (i, &b) in chunk.iter().enumerate() {
            if b == b'=' {
                if i < 2 {
                    return Err("invalid base64 padding".to_string());
                }
                pad += 1;
            } else if pad > 0 {
                return Err("invalid base64 padding".to_string());
            } else {
                vals[i] = match b {
                    b'A'..=b'Z' => b - b'A',
                    b'a'..=b'z' => b - b'a' + 26,
                    b'0'..=b'9' => b - b'0' + 52,
                    b'+' => 62,
                    b'/' => 63,
                    _ => return Err(format!("invalid base64 character `{}`", b as char)),
                };
            }
        }
        if pad > 0 {
            seen_pad = true;
        }
        let triple = ((vals[0] as u32) << 18)
            | ((vals[1] as u32) << 12)
            | ((vals[2] as u32) << 6)
            | (vals[3] as u32);
        out.push(((triple >> 16) & 0xff) as u8);
        if pad < 2 {
            out.push(((triple >> 8) & 0xff) as u8);
        }
        if pad < 1 {
            out.push((triple & 0xff) as u8);
        }
    }
    Ok(out)
}
