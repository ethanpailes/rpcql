// Package rpcqlmysql wraps the generic plan-only rpcql-mysql C API via cgo.
package rpcqlmysql

/*
#cgo CFLAGS: -I${SRCDIR}/../../rpcql-mysql/include
#cgo LDFLAGS: -L${SRCDIR}/../../target/debug -L${SRCDIR}/../../target/release -lrpcql_mysql
#cgo linux LDFLAGS: -Wl,-rpath,${SRCDIR}/../../target/debug -Wl,-rpath,${SRCDIR}/../../target/release
#cgo darwin LDFLAGS: -Wl,-rpath,${SRCDIR}/../../target/debug -Wl,-rpath,${SRCDIR}/../../target/release
#include <stdlib.h>
#include "rpcql_mysql.h"
*/
import "C"

import (
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"sync"
	"unsafe"
)

// Planner caches parsed rpcql-mysql modules and plans queries/modifications into (sql, params).
type Planner struct {
	mu      sync.Mutex
	modules map[string]*C.RpcqlMysqlModule
}

var defaultPlanner = &Planner{
	modules: make(map[string]*C.RpcqlMysqlModule),
}

// DefaultPlanner returns the process-wide cached Planner instance.
func DefaultPlanner() *Planner {
	return defaultPlanner
}

// ColumnInfo represents one row from IntrospectSQL().
type ColumnInfo struct {
	Table      string `json:"table"`
	Column     string `json:"column"`
	DataType   string `json:"data_type"`
	ColumnType string `json:"column_type"`
	NotNull    bool   `json:"not_null"`
}

// IntrospectSQL returns the SQL query against information_schema.columns for DATABASE().
func IntrospectSQL() string {
	return C.GoString(C.rpcql_mysql_introspect_sql())
}

// PlanQuery evaluates a query's script phase and returns parameterized MySQL SQL (`?`) and args.
func (planner *Planner) PlanQuery(moduleJSON, query string, argsJSON []byte) (string, []any, error) {
	planner.mu.Lock()
	defer planner.mu.Unlock()

	mod, err := planner.loadModuleLocked(moduleJSON)
	if err != nil {
		return "", nil, err
	}
	cQuery := C.CString(query)
	defer C.free(unsafe.Pointer(cQuery))
	cArgs := C.CString(string(argsJSON))
	defer C.free(unsafe.Pointer(cArgs))

	var cPlan *C.char
	var cErr *C.char
	if C.rpcql_mysql_plan_query_json(mod, cQuery, cArgs, &cPlan, &cErr) != 0 {
		return "", nil, takeError(cErr)
	}
	defer C.rpcql_mysql_string_free(cPlan)
	sqlText, params, _, err := decodePlan(C.GoString(cPlan))
	return sqlText, params, err
}

// PlanQueryValueJSON evaluates a composite or single-row query's script phase and returns the
// raw JSON plan `{"queries":[...],"template":...}`.
func (planner *Planner) PlanQueryValueJSON(moduleJSON, query string, argsJSON []byte) ([]byte, error) {
	planner.mu.Lock()
	defer planner.mu.Unlock()

	mod, err := planner.loadModuleLocked(moduleJSON)
	if err != nil {
		return nil, err
	}
	cQuery := C.CString(query)
	defer C.free(unsafe.Pointer(cQuery))
	cArgs := C.CString(string(argsJSON))
	defer C.free(unsafe.Pointer(cArgs))

	var cPlan *C.char
	var cErr *C.char
	if C.rpcql_mysql_plan_query_value_json(mod, cQuery, cArgs, &cPlan, &cErr) != 0 {
		return nil, takeError(cErr)
	}
	defer C.rpcql_mysql_string_free(cPlan)
	return []byte(C.GoString(cPlan)), nil
}

// PlanMod evaluates a modify's script phase. Returns ok=false for a dynamically empty no-op update.
func (planner *Planner) PlanMod(moduleJSON, modify string, argsJSON []byte) (string, []any, bool, error) {
	planner.mu.Lock()
	defer planner.mu.Unlock()

	mod, err := planner.loadModuleLocked(moduleJSON)
	if err != nil {
		return "", nil, false, err
	}
	cMod := C.CString(modify)
	defer C.free(unsafe.Pointer(cMod))
	cArgs := C.CString(string(argsJSON))
	defer C.free(unsafe.Pointer(cArgs))

	var cPlan *C.char
	var cErr *C.char
	if C.rpcql_mysql_plan_mod_json(mod, cMod, cArgs, &cPlan, &cErr) != 0 {
		return "", nil, false, takeError(cErr)
	}
	defer C.rpcql_mysql_string_free(cPlan)
	return decodePlan(C.GoString(cPlan))
}

// VerifySchema checks a module's referenced schema against introspected live columns.
func (planner *Planner) VerifySchema(moduleJSON string, columns []ColumnInfo) error {
	raw, err := json.Marshal(columns)
	if err != nil {
		return err
	}
	planner.mu.Lock()
	defer planner.mu.Unlock()

	mod, err := planner.loadModuleLocked(moduleJSON)
	if err != nil {
		return err
	}
	cCols := C.CString(string(raw))
	defer C.free(unsafe.Pointer(cCols))
	var cErr *C.char
	if C.rpcql_mysql_verify_schema_json(mod, cCols, &cErr) != 0 {
		return takeError(cErr)
	}
	return nil
}

func (planner *Planner) loadModuleLocked(moduleJSON string) (*C.RpcqlMysqlModule, error) {
	if cached, ok := planner.modules[moduleJSON]; ok {
		return cached, nil
	}
	cJSON := C.CString(moduleJSON)
	defer C.free(unsafe.Pointer(cJSON))
	var modPtr *C.RpcqlMysqlModule
	var cErr *C.char
	if C.rpcql_mysql_module_load(cJSON, &modPtr, &cErr) != 0 {
		return nil, takeError(cErr)
	}
	planner.modules[moduleJSON] = modPtr
	return modPtr, nil
}

type wireParam struct {
	Kind  string          `json:"kind"`
	Value json.RawMessage `json:"value"`
}

type wirePlan struct {
	SQL    string      `json:"sql"`
	Params []wireParam `json:"params"`
}

func decodePlan(raw string) (string, []any, bool, error) {
	if raw == "null" {
		return "", nil, false, nil
	}
	var wp wirePlan
	if err := json.Unmarshal([]byte(raw), &wp); err != nil {
		return "", nil, false, err
	}
	params := make([]any, len(wp.Params))
	for i, p := range wp.Params {
		switch p.Kind {
		case "null":
			params[i] = nil
		case "bool":
			var val bool
			if err := json.Unmarshal(p.Value, &val); err != nil {
				return "", nil, false, err
			}
			params[i] = val
		case "int":
			var val int64
			if err := json.Unmarshal(p.Value, &val); err != nil {
				return "", nil, false, err
			}
			params[i] = val
		case "float8":
			var val float64
			if err := json.Unmarshal(p.Value, &val); err != nil {
				return "", nil, false, err
			}
			params[i] = val
		case "blob":
			var b64 string
			if err := json.Unmarshal(p.Value, &b64); err != nil {
				return "", nil, false, err
			}
			decoded, err := base64.StdEncoding.DecodeString(b64)
			if err != nil {
				return "", nil, false, err
			}
			params[i] = decoded
		default:
			var val string
			if err := json.Unmarshal(p.Value, &val); err != nil {
				return "", nil, false, fmt.Errorf("rpcqlmysql: decode param %q: %w", p.Kind, err)
			}
			params[i] = val
		}
	}
	return wp.SQL, params, true, nil
}

func takeError(cErr *C.char) error {
	if cErr == nil {
		return errors.New("rpcqlmysql: unknown error")
	}
	defer C.rpcql_mysql_string_free(cErr)
	return errors.New(C.GoString(cErr))
}
