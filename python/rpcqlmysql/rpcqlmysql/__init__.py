"""Thin ctypes wrapper around the plan-only rpcql-mysql C API."""

from __future__ import annotations

import base64
import ctypes
from ctypes import POINTER, byref, c_char_p, c_int, c_void_p
import ctypes.util
import json
import os
from pathlib import Path
import sys
import threading
from typing import Any


class RpcqlMysqlError(RuntimeError):
    """Raised when a call into ``librpcql_mysql`` fails."""


def _default_lib_names() -> list[str]:
    if sys.platform == "darwin":
        return ["librpcql_mysql.dylib"]
    if sys.platform == "win32":
        return ["rpcql_mysql.dll", "librpcql_mysql.dll"]
    return ["librpcql_mysql.so"]


def _load_library(lib_path: str | os.PathLike[str] | None = None) -> ctypes.CDLL:
    candidates: list[str] = []
    if lib_path is not None:
        candidates.append(os.fspath(lib_path))
    else:
        env_path = os.environ.get("RPCQL_MYSQL_LIB")
        if env_path:
            candidates.append(env_path)
        else:
            names = _default_lib_names()
            here = Path(__file__).resolve()
            for parent in here.parents:
                for profile in ("debug", "release"):
                    target_dir = parent / "target" / profile
                    if target_dir.is_dir():
                        for name in names:
                            candidate = target_dir / name
                            if candidate.is_file():
                                candidates.append(str(candidate))
            found = ctypes.util.find_library("rpcql_mysql")
            if found:
                candidates.append(found)
            candidates.extend(names)

    last_err: OSError | None = None
    for candidate in candidates:
        try:
            lib = ctypes.CDLL(candidate)
            _configure_signatures(lib)
            return lib
        except OSError as exc:
            last_err = exc

    searched = ", ".join(candidates) if candidates else "<none>"
    raise RpcqlMysqlError(
        f"failed to load librpcql_mysql (tried: {searched}; "
        f"build with `cargo build -p rpcql-mysql` or set RPCQL_MYSQL_LIB): {last_err}"
    )


def _configure_signatures(lib: ctypes.CDLL) -> None:
    lib.rpcql_mysql_module_load.argtypes = [c_char_p, POINTER(c_void_p), POINTER(c_void_p)]
    lib.rpcql_mysql_module_load.restype = c_int

    lib.rpcql_mysql_module_free.argtypes = [c_void_p]
    lib.rpcql_mysql_module_free.restype = None

    lib.rpcql_mysql_plan_query_json.argtypes = [
        c_void_p,
        c_char_p,
        c_char_p,
        POINTER(c_void_p),
        POINTER(c_void_p),
    ]
    lib.rpcql_mysql_plan_query_json.restype = c_int

    lib.rpcql_mysql_plan_query_value_json.argtypes = [
        c_void_p,
        c_char_p,
        c_char_p,
        POINTER(c_void_p),
        POINTER(c_void_p),
    ]
    lib.rpcql_mysql_plan_query_value_json.restype = c_int

    lib.rpcql_mysql_plan_mod_json.argtypes = [
        c_void_p,
        c_char_p,
        c_char_p,
        POINTER(c_void_p),
        POINTER(c_void_p),
    ]
    lib.rpcql_mysql_plan_mod_json.restype = c_int

    lib.rpcql_mysql_verify_schema_json.argtypes = [c_void_p, c_char_p, POINTER(c_void_p)]
    lib.rpcql_mysql_verify_schema_json.restype = c_int

    lib.rpcql_mysql_introspect_sql.argtypes = []
    lib.rpcql_mysql_introspect_sql.restype = c_char_p

    lib.rpcql_mysql_string_free.argtypes = [c_void_p]
    lib.rpcql_mysql_string_free.restype = None


def _take_c_string(lib: ctypes.CDLL, ptr: c_void_p) -> str:
    if not ptr.value:
        return ""
    try:
        return ctypes.string_at(ptr.value).decode("utf-8")
    finally:
        lib.rpcql_mysql_string_free(ptr)


def _decode_plan(raw: str) -> tuple[str, list[Any]] | None:
    parsed = json.loads(raw)
    if parsed is None:
        return None
    params: list[Any] = []
    for item in parsed["params"]:
        kind = item["kind"]
        if kind == "null":
            params.append(None)
        elif kind == "blob":
            params.append(base64.b64decode(item["value"]))
        else:
            params.append(item["value"])
    return parsed["sql"], params


def qmark_to_pyformat(sql: str) -> str:
    """Converts unquoted ``?`` placeholders to ``%s`` and escapes ``%`` for pymysql/mysqlclient."""
    out: list[str] = []
    in_single = False
    in_backtick = False
    i = 0
    length = len(sql)
    while i < length:
        ch = sql[i]
        if in_single:
            out.append(ch)
            if ch == "\\" and i + 1 < length:
                i += 1
                nxt = sql[i]
                out.append(nxt)
                if nxt == "%":
                    out.append("%")
            elif ch == "'":
                if i + 1 < length and sql[i + 1] == "'":
                    i += 1
                    out.append(sql[i])
                else:
                    in_single = False
            elif ch == "%":
                out.append("%")
        elif in_backtick:
            out.append(ch)
            if ch == "`":
                if i + 1 < length and sql[i + 1] == "`":
                    i += 1
                    out.append(sql[i])
                else:
                    in_backtick = False
            elif ch == "%":
                out.append("%")
        else:
            if ch == "'":
                in_single = True
                out.append(ch)
            elif ch == "`":
                in_backtick = True
                out.append(ch)
            elif ch == "?":
                out.append("%s")
            elif ch == "%":
                out.append("%%")
            else:
                out.append(ch)
        i += 1
    return "".join(out)


class _Planner:
    def __init__(self, lib_path: str | os.PathLike[str] | None = None) -> None:
        self._lib = _load_library(lib_path)
        self._lock = threading.RLock()
        self._modules: dict[str, c_void_p] = {}

    def _load_module_locked(self, module_json: str) -> c_void_p:
        cached = self._modules.get(module_json)
        if cached is not None:
            return cached
        mod_ptr = c_void_p()
        err_ptr = c_void_p()
        rc = self._lib.rpcql_mysql_module_load(
            module_json.encode("utf-8"),
            byref(mod_ptr),
            byref(err_ptr),
        )
        if rc != 0:
            raise RpcqlMysqlError(_take_c_string(self._lib, err_ptr) or "rpcqlmysql: unknown error")
        self._modules[module_json] = mod_ptr
        return mod_ptr

    def introspect_sql(self) -> str:
        raw = self._lib.rpcql_mysql_introspect_sql()
        return raw.decode("utf-8") if raw else ""

    def plan_query(self, module_json: str, query: str, args_json: str) -> tuple[str, list[Any]]:
        with self._lock:
            mod_ptr = self._load_module_locked(module_json)
            plan_ptr = c_void_p()
            err_ptr = c_void_p()
            rc = self._lib.rpcql_mysql_plan_query_json(
                mod_ptr,
                query.encode("utf-8"),
                args_json.encode("utf-8"),
                byref(plan_ptr),
                byref(err_ptr),
            )
            if rc != 0:
                self._lib.rpcql_mysql_string_free(plan_ptr)
                raise RpcqlMysqlError(_take_c_string(self._lib, err_ptr) or "rpcqlmysql: unknown error")
            decoded = _decode_plan(_take_c_string(self._lib, plan_ptr))
            if decoded is None:
                raise RpcqlMysqlError("rpcqlmysql: unexpected null query plan")
            return decoded

    def plan_query_value_json(self, module_json: str, query: str, args_json: str) -> str:
        with self._lock:
            mod_ptr = self._load_module_locked(module_json)
            plan_ptr = c_void_p()
            err_ptr = c_void_p()
            rc = self._lib.rpcql_mysql_plan_query_value_json(
                mod_ptr,
                query.encode("utf-8"),
                args_json.encode("utf-8"),
                byref(plan_ptr),
                byref(err_ptr),
            )
            if rc != 0:
                self._lib.rpcql_mysql_string_free(plan_ptr)
                raise RpcqlMysqlError(_take_c_string(self._lib, err_ptr) or "rpcqlmysql: unknown error")
            return _take_c_string(self._lib, plan_ptr)

    def plan_mod(self, module_json: str, modify: str, args_json: str) -> tuple[str, list[Any]] | None:
        with self._lock:
            mod_ptr = self._load_module_locked(module_json)
            plan_ptr = c_void_p()
            err_ptr = c_void_p()
            rc = self._lib.rpcql_mysql_plan_mod_json(
                mod_ptr,
                modify.encode("utf-8"),
                args_json.encode("utf-8"),
                byref(plan_ptr),
                byref(err_ptr),
            )
            if rc != 0:
                self._lib.rpcql_mysql_string_free(plan_ptr)
                raise RpcqlMysqlError(_take_c_string(self._lib, err_ptr) or "rpcqlmysql: unknown error")
            return _decode_plan(_take_c_string(self._lib, plan_ptr))

    def verify_schema(self, module_json: str, columns: list[dict[str, Any]]) -> None:
        with self._lock:
            mod_ptr = self._load_module_locked(module_json)
            err_ptr = c_void_p()
            rc = self._lib.rpcql_mysql_verify_schema_json(
                mod_ptr,
                json.dumps(columns).encode("utf-8"),
                byref(err_ptr),
            )
            if rc != 0:
                raise RpcqlMysqlError(_take_c_string(self._lib, err_ptr) or "rpcqlmysql: unknown error")


_default_lock = threading.Lock()
_default_planner: _Planner | None = None


def _get_planner() -> _Planner:
    global _default_planner
    if _default_planner is None:
        with _default_lock:
            if _default_planner is None:
                _default_planner = _Planner()
    return _default_planner


def introspect_sql() -> str:
    return _get_planner().introspect_sql()


def plan_query(module_json: str, query: str, args_json: str) -> tuple[str, list[Any]]:
    return _get_planner().plan_query(module_json, query, args_json)


def plan_query_value_json(module_json: str, query: str, args_json: str) -> str:
    return _get_planner().plan_query_value_json(module_json, query, args_json)


def plan_mod(module_json: str, modify: str, args_json: str) -> tuple[str, list[Any]] | None:
    return _get_planner().plan_mod(module_json, modify, args_json)


def verify_schema(module_json: str, columns: list[dict[str, Any]]) -> None:
    _get_planner().verify_schema(module_json, columns)


__all__ = [
    "RpcqlMysqlError",
    "introspect_sql",
    "plan_query",
    "plan_query_value_json",
    "plan_mod",
    "qmark_to_pyformat",
    "verify_schema",
]
