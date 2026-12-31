"""Thin ctypes wrapper around the generic rpcql-sqlite C API."""

from __future__ import annotations

import ctypes
from ctypes import POINTER, byref, c_char_p, c_int, c_int64, c_void_p
import ctypes.util
import os
from pathlib import Path
import sys
import threading
from types import TracebackType


class RpcqlSqliteError(RuntimeError):
    """Raised when a call into ``librpcql_sqlite`` fails."""


def _default_lib_names() -> list[str]:
    if sys.platform == "darwin":
        return ["librpcql_sqlite.dylib"]
    if sys.platform == "win32":
        return ["rpcql_sqlite.dll", "librpcql_sqlite.dll"]
    return ["librpcql_sqlite.so"]


def _load_library(lib_path: str | os.PathLike[str] | None = None) -> ctypes.CDLL:
    candidates: list[str] = []
    if lib_path is not None:
        candidates.append(os.fspath(lib_path))
    else:
        env_path = os.environ.get("RPCQL_SQLITE_LIB")
        if env_path:
            candidates.append(env_path)
        else:
            names = _default_lib_names()
            here = Path(__file__).resolve()
            # Mirror go/rpcqlsqlite: check the workspace target/{debug,release} directories.
            for parent in here.parents:
                for profile in ("debug", "release"):
                    target_dir = parent / "target" / profile
                    if target_dir.is_dir():
                        for name in names:
                            candidate = target_dir / name
                            if candidate.is_file():
                                candidates.append(str(candidate))
            found = ctypes.util.find_library("rpcql_sqlite")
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
    raise RpcqlSqliteError(
        f"failed to load librpcql_sqlite (tried: {searched}; "
        f"build with `cargo build -p rpcql-sqlite` or set RPCQL_SQLITE_LIB): {last_err}"
    )


def _configure_signatures(lib: ctypes.CDLL) -> None:
    lib.rpcql_sqlite_open.argtypes = [c_char_p, POINTER(c_void_p), POINTER(c_void_p)]
    lib.rpcql_sqlite_open.restype = c_int

    lib.rpcql_sqlite_close.argtypes = [c_void_p]
    lib.rpcql_sqlite_close.restype = None

    lib.rpcql_sqlite_exec_batch.argtypes = [c_void_p, c_char_p, POINTER(c_void_p)]
    lib.rpcql_sqlite_exec_batch.restype = c_int

    lib.rpcql_sqlite_module_load.argtypes = [c_char_p, POINTER(c_void_p), POINTER(c_void_p)]
    lib.rpcql_sqlite_module_load.restype = c_int

    lib.rpcql_sqlite_module_free.argtypes = [c_void_p]
    lib.rpcql_sqlite_module_free.restype = None

    lib.rpcql_sqlite_query_json.argtypes = [
        c_void_p,
        c_void_p,
        c_char_p,
        c_char_p,
        POINTER(c_void_p),
        POINTER(c_void_p),
    ]
    lib.rpcql_sqlite_query_json.restype = c_int

    lib.rpcql_sqlite_query_value_json.argtypes = [
        c_void_p,
        c_void_p,
        c_char_p,
        c_char_p,
        POINTER(c_void_p),
        POINTER(c_void_p),
    ]
    lib.rpcql_sqlite_query_value_json.restype = c_int

    lib.rpcql_sqlite_mod_count_json.argtypes = [
        c_void_p,
        c_void_p,
        c_char_p,
        c_char_p,
        POINTER(c_int64),
        POINTER(c_void_p),
    ]
    lib.rpcql_sqlite_mod_count_json.restype = c_int

    lib.rpcql_sqlite_mod_rows_json.argtypes = [
        c_void_p,
        c_void_p,
        c_char_p,
        c_char_p,
        POINTER(c_void_p),
        POINTER(c_void_p),
    ]
    lib.rpcql_sqlite_mod_rows_json.restype = c_int

    lib.rpcql_sqlite_string_free.argtypes = [c_void_p]
    lib.rpcql_sqlite_string_free.restype = None


def _take_c_string(lib: ctypes.CDLL, ptr: c_void_p) -> str:
    if not ptr.value:
        return ""
    try:
        return ctypes.string_at(ptr.value).decode("utf-8")
    finally:
        lib.rpcql_sqlite_string_free(ptr)


def _encode_json_bytes(value: str | bytes) -> bytes:
    if isinstance(value, bytes):
        return value
    return value.encode("utf-8")


class Tx:
    """Active SQLite write transaction on a :class:`DB`."""

    def __init__(self, db: DB) -> None:
        self._db = db
        self._done = False

    def __enter__(self) -> Tx:
        return self

    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc: BaseException | None,
        tb: TracebackType | None,
    ) -> None:
        if not self._done:
            if exc_type is None:
                self.commit()
            else:
                self.rollback()

    def commit(self) -> None:
        """Commits the transaction."""
        if self._done:
            return
        self._done = True
        self._db.exec_batch("COMMIT;")

    def rollback(self) -> None:
        """Rolls back the transaction (safe to call after :meth:`commit`)."""
        if self._done:
            return
        self._done = True
        self._db.exec_batch("ROLLBACK;")

    def query_json(self, module_json: str, query: str, args_json: str | bytes) -> str:
        return self._db.query_json(module_json, query, args_json)

    def query_value_json(self, module_json: str, query: str, args_json: str | bytes) -> str:
        return self._db.query_value_json(module_json, query, args_json)

    def mod_count_json(self, module_json: str, modify: str, args_json: str | bytes) -> int:
        return self._db.mod_count_json(module_json, modify, args_json)

    def mod_rows_json(self, module_json: str, modify: str, args_json: str | bytes) -> str:
        return self._db.mod_rows_json(module_json, modify, args_json)


class DB:
    """Open SQLite database managed by ``rpcql-sqlite`` with cached compiled modules."""

    def __init__(
        self,
        path: str | os.PathLike[str],
        *,
        lib_path: str | os.PathLike[str] | None = None,
    ) -> None:
        self._lib = _load_library(lib_path)
        self._lock = threading.RLock()
        self._ptr: c_void_p | None = None
        self._modules: dict[str, c_void_p] = {}

        db_ptr = c_void_p()
        err_ptr = c_void_p()
        rc = self._lib.rpcql_sqlite_open(os.fspath(path).encode("utf-8"), byref(db_ptr), byref(err_ptr))
        if rc != 0:
            msg = _take_c_string(self._lib, err_ptr) or "rpcqlsqlite: unknown error"
            raise RpcqlSqliteError(msg)
        self._ptr = db_ptr

    def __enter__(self) -> DB:
        return self

    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc: BaseException | None,
        tb: TracebackType | None,
    ) -> None:
        self.close()

    def __del__(self) -> None:
        try:
            self.close()
        except Exception:
            pass

    def close(self) -> None:
        """Frees cached modules and closes the underlying SQLite connection."""
        lock = getattr(self, "_lock", None)
        if lock is None:
            return
        with lock:
            if self._ptr is None:
                return
            for mod_ptr in self._modules.values():
                self._lib.rpcql_sqlite_module_free(mod_ptr)
            self._modules.clear()
            self._lib.rpcql_sqlite_close(self._ptr)
            self._ptr = None

    def exec_batch(self, sql: str) -> None:
        """Executes a SQL batch (DDL, PRAGMAs, seed scripts, etc.)."""
        with self._lock:
            db_ptr = self._require_open()
            err_ptr = c_void_p()
            rc = self._lib.rpcql_sqlite_exec_batch(db_ptr, sql.encode("utf-8"), byref(err_ptr))
            if rc != 0:
                msg = _take_c_string(self._lib, err_ptr) or "rpcqlsqlite: unknown error"
                raise RpcqlSqliteError(msg)

    def begin_immediate(self) -> Tx:
        """Starts a ``BEGIN IMMEDIATE`` write transaction."""
        self.exec_batch("BEGIN IMMEDIATE;")
        return Tx(self)

    def query_json(self, module_json: str, query: str, args_json: str | bytes) -> str:
        """Executes a ``query`` entry point and returns the raw JSON array of row objects."""
        with self._lock:
            db_ptr = self._require_open()
            mod_ptr = self._load_module_locked(module_json)
            rows_ptr = c_void_p()
            err_ptr = c_void_p()
            rc = self._lib.rpcql_sqlite_query_json(
                db_ptr,
                mod_ptr,
                query.encode("utf-8"),
                _encode_json_bytes(args_json),
                byref(rows_ptr),
                byref(err_ptr),
            )
            if rc != 0:
                self._lib.rpcql_sqlite_string_free(rows_ptr)
                msg = _take_c_string(self._lib, err_ptr) or "rpcqlsqlite: unknown error"
                raise RpcqlSqliteError(msg)
            return _take_c_string(self._lib, rows_ptr)

    def query_value_json(self, module_json: str, query: str, args_json: str | bytes) -> str:
        """Executes any ``query`` entry point and returns the raw serialized JSON value."""
        with self._lock:
            db_ptr = self._require_open()
            mod_ptr = self._load_module_locked(module_json)
            val_ptr = c_void_p()
            err_ptr = c_void_p()
            rc = self._lib.rpcql_sqlite_query_value_json(
                db_ptr,
                mod_ptr,
                query.encode("utf-8"),
                _encode_json_bytes(args_json),
                byref(val_ptr),
                byref(err_ptr),
            )
            if rc != 0:
                self._lib.rpcql_sqlite_string_free(val_ptr)
                msg = _take_c_string(self._lib, err_ptr) or "rpcqlsqlite: unknown error"
                raise RpcqlSqliteError(msg)
            return _take_c_string(self._lib, val_ptr)

    def mod_count_json(self, module_json: str, modify: str, args_json: str | bytes) -> int:
        """Executes a ``modify`` entry point returning an affected-row count."""
        with self._lock:
            db_ptr = self._require_open()
            mod_ptr = self._load_module_locked(module_json)
            count = c_int64()
            err_ptr = c_void_p()
            rc = self._lib.rpcql_sqlite_mod_count_json(
                db_ptr,
                mod_ptr,
                modify.encode("utf-8"),
                _encode_json_bytes(args_json),
                byref(count),
                byref(err_ptr),
            )
            if rc != 0:
                msg = _take_c_string(self._lib, err_ptr) or "rpcqlsqlite: unknown error"
                raise RpcqlSqliteError(msg)
            return int(count.value)

    def mod_rows_json(self, module_json: str, modify: str, args_json: str | bytes) -> str:
        """Executes a ``modify`` entry point returning ``RETURNING`` rows as a JSON array."""
        with self._lock:
            db_ptr = self._require_open()
            mod_ptr = self._load_module_locked(module_json)
            rows_ptr = c_void_p()
            err_ptr = c_void_p()
            rc = self._lib.rpcql_sqlite_mod_rows_json(
                db_ptr,
                mod_ptr,
                modify.encode("utf-8"),
                _encode_json_bytes(args_json),
                byref(rows_ptr),
                byref(err_ptr),
            )
            if rc != 0:
                self._lib.rpcql_sqlite_string_free(rows_ptr)
                msg = _take_c_string(self._lib, err_ptr) or "rpcqlsqlite: unknown error"
                raise RpcqlSqliteError(msg)
            return _take_c_string(self._lib, rows_ptr)

    def _require_open(self) -> c_void_p:
        if self._ptr is None:
            raise RpcqlSqliteError("rpcqlsqlite: database is closed")
        return self._ptr

    def _load_module_locked(self, module_json: str) -> c_void_p:
        cached = self._modules.get(module_json)
        if cached is not None:
            return cached
        mod_ptr = c_void_p()
        err_ptr = c_void_p()
        rc = self._lib.rpcql_sqlite_module_load(
            module_json.encode("utf-8"),
            byref(mod_ptr),
            byref(err_ptr),
        )
        if rc != 0:
            msg = _take_c_string(self._lib, err_ptr) or "rpcqlsqlite: unknown error"
            raise RpcqlSqliteError(msg)
        self._modules[module_json] = mod_ptr
        return mod_ptr


def open_db(
    path: str | os.PathLike[str],
    *,
    lib_path: str | os.PathLike[str] | None = None,
) -> DB:
    """Opens a SQLite database at ``path`` (pass ``":memory:"`` for an in-memory database)."""
    return DB(path, lib_path=lib_path)


open = open_db

__all__ = ["DB", "Tx", "RpcqlSqliteError", "open", "open_db"]
