// Package rpcqlsqlite wraps the generic rpcql-sqlite C API via cgo.
package rpcqlsqlite

/*
#cgo CFLAGS: -I${SRCDIR}/../../rpcql-sqlite/include
#cgo LDFLAGS: -L${SRCDIR}/../../target/debug -L${SRCDIR}/../../target/release -lrpcql_sqlite
#cgo linux LDFLAGS: -Wl,-rpath,${SRCDIR}/../../target/debug -Wl,-rpath,${SRCDIR}/../../target/release
#cgo darwin LDFLAGS: -Wl,-rpath,${SRCDIR}/../../target/debug -Wl,-rpath,${SRCDIR}/../../target/release
#include <stdlib.h>
#include "rpcql_sqlite.h"
*/
import "C"

import (
	"errors"
	"sync"
	"unsafe"
)

// DB wraps an open SQLite database managed by rpcql-sqlite and caches parsed rpcql modules.
type DB struct {
	mu      sync.Mutex
	ptr     *C.RpcqlSqliteDb
	modules map[string]*C.RpcqlSqliteModule
}

// Tx represents an active SQLite transaction on a DB.
type Tx struct {
	db   *DB
	done bool
}

// Open opens the SQLite database at path (pass ":memory:" for an in-memory database).
func Open(path string) (*DB, error) {
	cPath := C.CString(path)
	defer C.free(unsafe.Pointer(cPath))

	var dbPtr *C.RpcqlSqliteDb
	var cErr *C.char
	if C.rpcql_sqlite_open(cPath, &dbPtr, &cErr) != 0 {
		return nil, takeError(cErr)
	}
	return &DB{
		ptr:     dbPtr,
		modules: make(map[string]*C.RpcqlSqliteModule),
	}, nil
}

// Close frees cached modules and closes the underlying SQLite connection.
func (db *DB) Close() error {
	db.mu.Lock()
	defer db.mu.Unlock()
	if db.ptr == nil {
		return nil
	}
	for _, mod := range db.modules {
		C.rpcql_sqlite_module_free(mod)
	}
	db.modules = nil
	C.rpcql_sqlite_close(db.ptr)
	db.ptr = nil
	return nil
}

// ExecBatch executes a SQL script (DDL, PRAGMAs, seed scripts, etc.).
func (db *DB) ExecBatch(sql string) error {
	db.mu.Lock()
	defer db.mu.Unlock()
	if db.ptr == nil {
		return errors.New("rpcqlsqlite: database is closed")
	}
	cSQL := C.CString(sql)
	defer C.free(unsafe.Pointer(cSQL))
	var cErr *C.char
	if C.rpcql_sqlite_exec_batch(db.ptr, cSQL, &cErr) != 0 {
		return takeError(cErr)
	}
	return nil
}

// BeginImmediate starts a `BEGIN IMMEDIATE` write transaction.
func (db *DB) BeginImmediate() (*Tx, error) {
	if err := db.ExecBatch("BEGIN IMMEDIATE;"); err != nil {
		return nil, err
	}
	return &Tx{db: db}, nil
}

// Commit commits the transaction.
func (tx *Tx) Commit() error {
	if tx.done {
		return nil
	}
	tx.done = true
	return tx.db.ExecBatch("COMMIT;")
}

// Rollback rolls back the transaction (safe to defer after Commit).
func (tx *Tx) Rollback() error {
	if tx.done {
		return nil
	}
	tx.done = true
	return tx.db.ExecBatch("ROLLBACK;")
}

// QueryJSON executes a `query` entry point and returns the raw JSON array of row objects.
func (db *DB) QueryJSON(moduleJSON, query string, argsJSON []byte) ([]byte, error) {
	db.mu.Lock()
	defer db.mu.Unlock()
	mod, err := db.loadModuleLocked(moduleJSON)
	if err != nil {
		return nil, err
	}
	cQuery := C.CString(query)
	defer C.free(unsafe.Pointer(cQuery))
	cArgs := C.CString(string(argsJSON))
	defer C.free(unsafe.Pointer(cArgs))

	var cRows *C.char
	var cErr *C.char
	if C.rpcql_sqlite_query_json(db.ptr, mod, cQuery, cArgs, &cRows, &cErr) != 0 {
		return nil, takeError(cErr)
	}
	defer C.rpcql_sqlite_string_free(cRows)
	return []byte(C.GoString(cRows)), nil
}

// QueryValueJSON executes any `query` entry point (including `First<R>`, `One<R>`, and composite
// returns) and returns the raw serialized JSON value.
func (db *DB) QueryValueJSON(moduleJSON, query string, argsJSON []byte) ([]byte, error) {
	db.mu.Lock()
	defer db.mu.Unlock()
	mod, err := db.loadModuleLocked(moduleJSON)
	if err != nil {
		return nil, err
	}
	cQuery := C.CString(query)
	defer C.free(unsafe.Pointer(cQuery))
	cArgs := C.CString(string(argsJSON))
	defer C.free(unsafe.Pointer(cArgs))

	var cVal *C.char
	var cErr *C.char
	if C.rpcql_sqlite_query_value_json(db.ptr, mod, cQuery, cArgs, &cVal, &cErr) != 0 {
		return nil, takeError(cErr)
	}
	defer C.rpcql_sqlite_string_free(cVal)
	return []byte(C.GoString(cVal)), nil
}

// ModCountJSON executes a `modify` entry point returning an affected-row count.
func (db *DB) ModCountJSON(moduleJSON, modify string, argsJSON []byte) (int64, error) {
	db.mu.Lock()
	defer db.mu.Unlock()
	mod, err := db.loadModuleLocked(moduleJSON)
	if err != nil {
		return 0, err
	}
	cMod := C.CString(modify)
	defer C.free(unsafe.Pointer(cMod))
	cArgs := C.CString(string(argsJSON))
	defer C.free(unsafe.Pointer(cArgs))

	var count C.int64_t
	var cErr *C.char
	if C.rpcql_sqlite_mod_count_json(db.ptr, mod, cMod, cArgs, &count, &cErr) != 0 {
		return 0, takeError(cErr)
	}
	return int64(count), nil
}

// ModRowsJSON executes a `modify` entry point returning `RETURNING` rows as a JSON array.
func (db *DB) ModRowsJSON(moduleJSON, modify string, argsJSON []byte) ([]byte, error) {
	db.mu.Lock()
	defer db.mu.Unlock()
	mod, err := db.loadModuleLocked(moduleJSON)
	if err != nil {
		return nil, err
	}
	cMod := C.CString(modify)
	defer C.free(unsafe.Pointer(cMod))
	cArgs := C.CString(string(argsJSON))
	defer C.free(unsafe.Pointer(cArgs))

	var cRows *C.char
	var cErr *C.char
	if C.rpcql_sqlite_mod_rows_json(db.ptr, mod, cMod, cArgs, &cRows, &cErr) != 0 {
		return nil, takeError(cErr)
	}
	defer C.rpcql_sqlite_string_free(cRows)
	return []byte(C.GoString(cRows)), nil
}

func (tx *Tx) QueryJSON(moduleJSON, query string, argsJSON []byte) ([]byte, error) {
	return tx.db.QueryJSON(moduleJSON, query, argsJSON)
}

func (tx *Tx) QueryValueJSON(moduleJSON, query string, argsJSON []byte) ([]byte, error) {
	return tx.db.QueryValueJSON(moduleJSON, query, argsJSON)
}

func (tx *Tx) ModCountJSON(moduleJSON, modify string, argsJSON []byte) (int64, error) {
	return tx.db.ModCountJSON(moduleJSON, modify, argsJSON)
}

func (tx *Tx) ModRowsJSON(moduleJSON, modify string, argsJSON []byte) ([]byte, error) {
	return tx.db.ModRowsJSON(moduleJSON, modify, argsJSON)
}

func (db *DB) loadModuleLocked(moduleJSON string) (*C.RpcqlSqliteModule, error) {
	if db.ptr == nil {
		return nil, errors.New("rpcqlsqlite: database is closed")
	}
	if cached, ok := db.modules[moduleJSON]; ok {
		return cached, nil
	}
	cJSON := C.CString(moduleJSON)
	defer C.free(unsafe.Pointer(cJSON))
	var modPtr *C.RpcqlSqliteModule
	var cErr *C.char
	if C.rpcql_sqlite_module_load(cJSON, &modPtr, &cErr) != 0 {
		return nil, takeError(cErr)
	}
	db.modules[moduleJSON] = modPtr
	return modPtr, nil
}

func takeError(cErr *C.char) error {
	if cErr == nil {
		return errors.New("rpcqlsqlite: unknown error")
	}
	defer C.rpcql_sqlite_string_free(cErr)
	return errors.New(C.GoString(cErr))
}
