# rpcql Semantics Specification (v1)

This document defines the execution model, type system, nullability model, and operation semantics of **rpcql** (v1). For the grammar, see [SYNTAX.md](./SYNTAX.md). For the high-level vision, see [README.md](./README.md).

---

## 1. Execution Model & Staging

rpcql is a **two-stage** query language with **ahead-of-time (AOT) static type checking**:

1. **Static Checking (Compile Time)**
   The compiler parses the module, resolves `import` declarations against the host database catalog, checks all types, staging boundaries, and aggregate contexts, and rejects ill-typed programs before executing any code.
2. **Script Phase**
   The caller invokes a `query` or `modify` entry point with typed RPC arguments. The script runs imperatively to assemble and return either an RPC-serializable value containing zero or more staged relation/row expressions (`rel R`, `First<R>`, or `One<R>`, for `query`) or a **modification expression** (`mod int`, `mod rel R`, `mod First<R>`, or `mod One<R>`, for `modify`) — an abstract query/modification plan/IR. No database tables are read or mutated during this phase. Every top-level `query` relation (including those inside composite returns) and every `.returning(...)` clause on a `modify` must have an **explicitly projected** column list (see §2.4); unprojected table scans (`SELECT *` / `RETURNING *`) are permitted only in intermediate expressions and helper `fn`s, not as top-level entry-point results.
3. **Database Phase (Query / Modification Phase)**
   The host engine compiles (e.g. lowers to SQL) and executes each returned relation or modification expression against the live database, returning the materialized query result (flat rows, single/optional row, or composite value) or, for `modify`, the affected-row count (`mod int`), `RETURNING` rows (`mod rel R`), or an optional/single `RETURNING` row (`mod First<R>` / `mod One<R>`). No-op modifications (`mod::noop`, empty bulk inserts, and dynamically empty updates) execute no SQL.

### 1.1 Staging Boundary & Cross-Stage Capture

A relation callback `\p -> qexpr` (or the `record_lit` argument of `.insert({ ... })`) constructs a fragment of a database query or modification expression. When `qexpr` references a variable or field path bound in an enclosing **script** scope (for example, `v` or `opts.min_age`):

- **Capture by value (snapshotting)**: The captured expression is evaluated **immediately** when the callback expression is evaluated in the script phase, and its value is attached to the query expression as a **bound query parameter** (never interpolated as text). Subsequent reassignment of a `var` binding in the script phase does **not** affect previously constructed relation expressions.
- **Capturable types**: Values whose type is a valid database column type (a pluggable host-engine scalar type `S` or `Maybe<S>`), `List<S>` and `List<Maybe<S>>` (used solely as the right-hand side of `in` inside `qexpr`), and query callbacks `\T -> U` (used solely as the callee of a call `cb(...)` inside `qexpr`) may be captured across the stage boundary. (Capturing a field `opts.min_age`, `opts.ids`, or a dereferenced pointer `*min_id` / `opts_ptr.min_age` of a script `struct` or pointer is valid as long as the resulting type is capturable; the value itself is snapshotted, not the whole `struct` or pointer.)
- **No script functions in queries; callback inlining**: Calling a user-defined script `fn` (or a script lambda) inside `qexpr` is a compile-time error. Only built-in operators, built-in scalar functions available in both phases (`is_unknown`, `cast`), built-in aggregate/window functions (in aggregate/window contexts), host-engine scalar functions, and captured `\T -> U` query callbacks may appear in `qexpr`.
  - When a captured callback `cb: \T -> U` is invoked as `cb(arg)` inside `qexpr` (with `cb(a, b)` passing `(a, b)` and `cb()` passing `()`), it is eliminated during the **script phase** via capture-avoiding AST substitution (inlining/beta-reduction), preserving any bound parameters `cb` itself already captured. No callbacks remain when the relation expression is lowered to SQL or relational algebra.
  - Because a callback can only capture already-constructed callback values from enclosing scopes, callbacks cannot call themselves recursively and substitution always terminates.
  - Substitution has **inlining (call-by-name)** semantics: if `cb` references its parameter more than once, an argument containing a non-deterministic host function (e.g. `random()`) may be evaluated multiple times.
  - To reuse query predicates or transformations, write a script `fn` that accepts/returns a `rel R` or returns a relation callback `\R -> T` (for instance, building a dynamic `OR` predicate across a `for` loop).

### 1.2 Value Semantics & Non-Null Pointers (`*T`)

By default, all script values (scalars, `Maybe<T>`, tuples, `struct`s, `enum`s, `List<T>`, `rel R`, and `mod T`) have **value semantics**:
- Assigning, passing, or capturing a value copies it logically (no implicit aliasing between bindings).
- `let` vs. `var` controls whether a binding can be reassigned. There is no borrow checker.
- `List<T>` operations (such as `append`) return new lists rather than mutating in place.

When shared mutable reference semantics are desired in the script phase, rpcql provides **non-null pointers** (`*T`):
- **Always occupied & safe**: A `*T` always points to a live value of type `T`. There is no `nil`/`null` pointer (use `Maybe<*T>` for an optional pointer), no pointer arithmetic, and no dangling pointers. Pointers are allocated in a per-query-invocation arena and freed together when the query finishes (so cyclic pointers never leak and require no GC).
- **Taking a reference (`&expr`)**:
  - `&x` (or `&s.a`, an interior field of a struct) is allowed only on mutable `var` bindings (or places reached by dereferencing an existing pointer, such as `&p.a` or `&*p`). Taking the address of an immutable `let` binding is a compile-time error.
  - **Aliasing**: Taking `&x` on a `var x` moves `x` into the arena so mutations through `*p` or `p.a` are visible through `x` (and vice versa). Copying `let t = x;` still copies `x`'s current value.
  - `&anon_expr` (e.g. `&Foo { a: 1 }` or `&(x + 1)`) allocates a fresh mutable arena cell initialized with `anon_expr`'s value and returns a `*T` pointing to it.
- **Mutability**: All `*T` are mutable pointers (there is no `*const T` vs. `*mut T`). `let p: *int = &x;` forbids reseating `p = &y;`, while `*p = 2;` and `p.a = 2;` are permitted.
- **Dereferencing (`*p`) & auto-deref**: `*p` reads the pointed-to value (or writes it on the LHS of `=`). The `.` operator automatically dereferences pointers for field access (`p.a`), tuple indexing (`p.0`), field assignment (`p.a = 2`), and relation/modification operations (`q.filter(...)`, `m.returning(...)`).
- **Equality**: `==` and `!=` on `*T` (and `Maybe<*T>`) compare pointer identity (same arena cell and field path), including when nested inside composite values compared with `==` / `!=` (without dereferencing the pointee; see §4.3). Ordering (`<`, `<=`, `>`, `>=`) is not defined on pointers.
- **Script phase only**: `*T` cannot appear in record field types or `query`/`modify` RPC parameter types. Dereferencing a captured pointer (`*p`, `p.a`) inside `qexpr` snapshots the dereferenced value at callback creation time.

### 1.3 Purity, Termination, and Runtime Errors

- **Purity**: The script phase has no side effects (no I/O, no network calls, no database access, no global mutable state).
- **Termination & size budgets**: Because scripts support `while` loops, recursive `fn`s, heap-allocated pointers (`&expr`), and callback inlining (which can duplicate ASTs if a callback uses its parameter multiple times), termination and memory/query size are not guaranteed statically. Embedders should enforce execution-step, recursion-depth, arena-cell, and query-AST-node budgets and abort the script phase with a runtime error if exceeded.
- **Script-phase runtime errors** abort query execution before touching the database. Standard causes include:
  - Negative argument to `limit(n)` or `offset(n)`.
  - Division or remainder by zero in script arithmetic (or integer overflow, per host scalar rules).
  - Step, recursion, arena-cell, or query-AST-node budget exhaustion, or exceeding `max_queries` embedded queries in a single composite return.
- **Query-phase runtime errors** (e.g. `one()` receiving 0 or more than 1 rows, database division by zero, overflow, invalid `CAST`, serialization failure, or query timeout) are reported by the host database engine or runtime.

---

## 2. Scoping, Modules & Imports

### 2.1 Lexical Scoping

- Top-level `type`, `struct`, `enum`, `fn`, `query`, and `modify` declarations are visible throughout the module (mutually recursive declarations are allowed).
- Top-level names within the same namespace (types vs. values) must be unique.
- Inside blocks, `let` and `var` introduce lexically scoped bindings visible from the statement after their declaration to the end of the enclosing block.
- Inner bindings may shadow outer bindings (including `let` re-binding the same name in the same block).

### 2.2 Table Imports

Database tables are **not** implicitly in scope; they may be referenced inline via `schema::name` (which yields the base table `name` from the host catalog with type `rel R_name`, without needing an `import`), or imported into scope via:

- `import schema::name;` — binds the value `name` in the current scope (module-level or block-level) to the base table `name` from the host catalog, with type `rel R_name` where `R_name` is the table's schema. It is a compile-time error if `name` does not exist in the catalog.

Wildcard table imports (`import schema::*;`) are not supported; import tables explicitly or reference them inline as `schema::name`.

**Precedence and shadowing**:
- Top-level `import schema::name;` declarations (and top-level value imports in general) share the top-level value namespace with `fn`, `query`, and `modify`; colliding names in the same module are a compile-time error.
- Two explicit `import schema::name;` declarations for the same name in the same scope are a compile-time error.
- A table imported inside a block is scoped to that block and follows normal shadowing rules (it may shadow outer bindings).
- Imported table bindings are immutable (they cannot be assigned to, though they may be shadowed by inner bindings).

### 2.3 Cross-File Modules & Imports

rpcql has a file-based, root-relative module system with **no** `mod` declaration keyword and **no** visibility modifiers (all top-level `type`, `struct`, `enum`, `fn`, `query`, and `modify` items are visible across modules):

- **On-disk layout (1-to-1 files and directories)**: Every project compiles from a single entry file (configured via `entry = "rpcql/queries.rpcql"` in `rpcql.toml`). All non-`schema` module paths are anchored at the directory containing that entry file:
  - `foo.rpcql` defines module `foo`.
  - `foo/bar.rpcql` defines submodule `foo::bar` (a directory `foo/` may exist without `foo.rpcql` as a pure namespace container, in which case `foo::bar` is valid while importing `foo` itself is an error).
  - `schema` is reserved for the database catalog; a file named `schema.rpcql` is a compile-time error.
- **Imports**: Module and symbol imports are top-level only and do not support `*` wildcards:
  - `import a::b;` imports module `a::b` and binds it to `b` (or `c` with `as c`).
  - `import a::b::Sym;` imports symbol `Sym` (`type`, `struct`, `enum`, `fn`, `query`, or `modify`) from module `a::b` and binds it to `Sym` (or `S` with `as S`).
  - Circular module imports (direct or indirect) are a compile-time error.
- **Fully qualified inline paths**: A multi-segment path such as `a::b::Foo`, `a::b::Order::Asc`, or `a::b::my_fn(...)` may be used directly without an explicit `import` line. When resolving a multi-segment path, local/imported module aliases and enums are checked before loading a root-relative module file.
- **Exporting entry points (root entry file only)**:
  - Only the entry file (`queries.rpcql`) exports `query` and `modify` entry points into the compiled interface (`interface.json`). Imports inside non-root modules are never transitively exported.
  - Entry points declared directly in the entry file are exported at `module: []`.
  - `import foo::my_query;` (or `as alias`) in the entry file exports `my_query` (or `alias`) flat at `module: []`.
  - `import a::foo;` in the entry file exports `a::foo`'s own `query` and `modify` entry points (non-recursively — submodules under `a/foo/` are not included) under `module: ["a", "foo"]` (or `["alias"]` with `as alias`).
  - Importing a pure-helper module (containing no `query`/`modify`) exports nothing at the interface layer.
  - Exporting two entry points with the same name in the same module, or exporting the same entry point twice, is a compile-time error.

### 2.4 Entry Points (`query` and `modify`)

A module may declare zero or more `query` and `modify` items. Both obey the same typing and scoping rules as a `fn`, except:
- Their parameter types must be serializable/accepted by the embedding RPC host (scalars, `Maybe<T>`, `List<T>`, tuples, `struct`s, and `enum`s composed thereof — not `*T`, records, `rel`, `mod`, `fn`, or `\`).
- Their return type annotation is optional (inferred from the body when omitted):
  - A `query` entry point may return any RPC-serializable script value (scalars, `unit`, `Maybe<T>`, `List<T>`, tuples, `struct`s, and `enum`s) containing zero or more staged relation/row values (`rel R`, `First<R>`, or `One<R>`, where each `R` is a concrete record type). Returning `mod ...`, `fn`, `\`, `*T`, a bare un-staged record, or a nested `rel`/`First`/`One` inside another `rel`/`First`/`One` is a compile-time error.
    - Plain top-level `rel R` queries keep the native flat-row fast path (e.g. `RETURNS TABLE(...)` on PostgreSQL, `returns` in `interface.json`).
    - All other query return shapes (including top-level `First<R>` / `One<R>`, scalars, `Maybe`, structs, enums, tuples, and lists) are materialized in the database phase by walking the returned script value in a defined order — struct and enum struct-variant fields in **declaration order**, tuple elements left-to-right, list elements `0..n`, and `Maybe` only when present — executing each embedded query in turn and replacing it with its rows (`List` for `rel R`, `null`/row for `First<R>`, single row for `One<R>`).
    - **Single-row cardinality operators**:
      - `r.first()` converts `rel R` to staged `First<R>` (0 or 1 row; lowers with `LIMIT 1`).
      - `r.one()` converts `rel R` to staged `One<R>` (exactly 1 row; lowers with `LIMIT 2`, failing at runtime if 0 or more than 1 rows are returned).
      - Because `First<R>` and `One<R>` are staged, script code cannot `match` on their contents or chain relational operators on them before execution (other than terminal `.lock_for_update` / `.lock_for_share`; see §6.11).
    - **Snapshot consistency & budgets**: Multi-query returns execute sequentially inside the caller's existing transaction/snapshot — `rpcql` does **not** implicitly start a transaction. Under `READ COMMITTED`, separate queries within one RPC can observe different snapshots (read skew) if a concurrent commit lands between them; wrap calls in an explicit `REPEATABLE READ` (or `SERIALIZABLE`) transaction when cross-query consistency is required. (PostgreSQL wrapper functions are marked `STABLE` — sharing the statement snapshot within a single wrapper call — except for queries containing `.lock_for_update` / `.lock_for_share`, which are marked `VOLATILE` and execute via mutable SPI.) A configurable `max_queries` budget (default `128`) bounds the number of queries a single invocation may emit.
  - A `modify` entry point must resolve to `mod int` (affected-row count), `mod rel R` (when `.returning(...)` is attached), `mod First<R>` (`.returning(...).first()`), or `mod One<R>` (`.returning(...).one()`), for some concrete record type `R`. Returning a bare `rel R`, `First<R>`, or `One<R>` from a `modify` is a compile-time error.
  - In both cases, no unresolved generic type parameters may remain in the return type when invoked; if any field type remains ambiguous (e.g. an unconstrained `unknown`), it is a compile-time error. Because every entry point's signature is fully resolved statically, compilers export the resolved interface (including `format_version`, `dialect`, a canonical `content_hash`, parameter types, transitively referenced `struct`s/`enum`s, and entry-point signatures for both queries and modifications) for downstream code generators.
- **Explicit output projection**: Every top-level `query` relation and every `.returning(...)` projection (producing `mod rel R`, `mod First<R>`, or `mod One<R>`) must have a column shape that is statically **explicit** (no `SELECT *` or `RETURNING *` at entry points). A base table scan is **implicit**; a relation becomes **explicit** when produced by a record literal (e.g. in `map`, `group_by`, `aggregate`, `window`, a 3-argument projecting join, or `returning`). It stays explicit across `filter`, `filter_join`, `exclude_join`, `sort`, `limit`, `offset`, `first`, `one`, `lock_for_update`, `lock_for_share`, `distinct`, record updates applied to an already-explicit relation, and set operations, 2-argument flat-merge joins, `if`/`match` branches, or multiple `return` paths where **every** contributing relation is explicit (`mod::noop` has no target table or projection and may appear alongside explicit returning branches for `mod rel R` and `mod First<R>`). Any implicit path reaching the top-level `query` return or `.returning(...)` result is a compile-time error.
- **Doc comments**: `///` doc comments attached to `query`, `modify`, `fn`, `type`, `struct`, `enum`, struct fields, and enum variants have no effect on typing or runtime execution, and are preserved in the exported JSON interface metadata for downstream code generators.

---

## 3. Data Model & Type System

### 3.1 Type Universe

| Category | Syntax | Notes |
| --- | --- | --- |
| Engine scalar types | `int`, `float64`, `string`, `timestamp`, ... | Pluggable, supplied by host engine (lowercase) |
| Boolean | `bool` | Required core scalar type (`true`, `false`) |
| Integer | `int` | Required core scalar type (used for `limit`, `offset`, `count`) |
| Nullable | `Maybe<T>` | Built-in; flattens nested `Maybe` (see §4) |
| List | `List<T>` | Script-phase homogeneous sequence |
| Unit | `()` | Single value `()` |
| Tuple | `(T1, T2, ...)` | Fixed-length heterogeneous product |
| Struct | `struct Name { ... }` | Nominal; **script phase only** |
| Enum | `enum Name { ... }` | Nominal tagged union; **script phase only** |
| Pointer | `*T` | Non-null mutable arena pointer; **script phase only** |
| Record | `{f1: T1, f2: T2, ...}` | Structural; **query/relation phase only** |
| Relation | `rel R` | Staged multiset of records of record type `R` |
| Single / optional row | `First<R>`, `One<R>` | Staged 0-or-1 (`First<R>`) or exactly-1 (`One<R>`) query or returning-modification result |
| Modification | `mod int`, `mod rel R`, `mod First<R>`, `mod One<R>` | Pending single-table `insert`, `update`, `update_from_join`, `delete`, or polymorphic `mod::noop` (value in script phase) |
| Script function | `fn(T) -> U` | First-class script function or lambda |
| Query callback | `\T -> U` | First-class relation-expression callback |

### 3.2 Records, Structs, and Enums

- **Records** exist only as the row type `R` of a `rel R` and as values inside `qexpr`.
  - Records are **structurally typed** and **field-order independent**: `{a: int, b: string}` and `{b: string, a: int}` are the same type.
  - In v1, every field type `Ti` of a record must be a valid database column type: a host-engine scalar type `S` (including `bool`, `int`) or `Maybe<S>`. Nested records, `struct`s, `enum`s, tuples, `List<T>`, `rel`, `mod`, `fn`, and `\` are not allowed as record field types in v1 (unless the host engine exposes a composite type such as `json` as an opaque scalar).
- **Structs** exist only in the script phase.
  - Structs are **nominally typed**: two distinct `struct` declarations with identical fields are distinct types.
  - Struct fields may hold any script-phase type (scalars, `Maybe<T>`, `List<T>`, tuples, other `struct`s, `enum`s, `rel R`, etc.).
- **Enums** exist only in the script phase.
  - Enums are **nominally typed** tagged unions (Rust-style), supporting unit (`A`), tuple (`B(T1, T2)`), and struct (`C { f: T }`) variants, as well as generic type parameters (`enum Result<T, E> { ... }`).
  - Variant names must be unique within an `enum`, and are always referenced qualified as `Enum::Variant`.
  - Variant payloads may hold any script-phase type. A unit variant `Enum::A` is a value of type `Enum`; a tuple variant `Enum::B(T1, T2)` also acts as a single-parameter constructor function `fn((T1, T2)) -> Enum`; an empty `enum Never {}` is uninhabited.
  - Enums are inspected via `match` (they cannot be captured directly across the stage boundary, though scalar values extracted inside a `match` arm may be captured normally).

### 3.3 Type Equality and Aliases

- `type Alias<...> = T;` is a **transparent** alias; `Alias` is interchangeable with its expansion `T`.
- `typeof(e)` resolves statically at compile time to the type of the script expression `e` without evaluating `e` (for an imported table `users`, `typeof(users)` is `rel R_users`). `e` must be well-typed and unambiguous in the enclosing scope where `typeof(e)` appears (e.g. a `fn` parameter typed `typeof(users)` references a module-level `import schema::users;`, not another parameter of the same `fn`).
- `rowof(e)` resolves statically at compile time to the record type `R` of a script expression `e` without evaluating `e`, where `e` has type `rel R`, `First<R>`, `One<R>`, `mod rel R`, `mod First<R>`, or `mod One<R>` (any other type, or an ambiguous `R`, is a compile-time error). Like `typeof(e)`, `e` is resolved in the enclosing scope where `rowof(e)` appears (parameters of a `fn`/`query`/`modify` are not in scope inside its own signature). `rowof` is a contextual keyword recognized only when immediately followed by `(` in `type_expr` position (so variables, columns, and types named `rowof` remain valid without `r#`), and works in record type updates (`rel rowof(users) { -password_hash }`), `type` aliases, `fn`/lambda parameter annotations, `suite` annotations, and other type positions.
- Tuples are equal iff they have the same arity and pairwise-equal element types.
- `rel R1 == rel R2` iff `R1 == R2`.
- `mod T1 == mod T2` iff `T1 == T2`.
- `fn(A1) -> B1 == fn(A2) -> B2` iff `A1 == A2` and `B1 == B2`.
- `\A1 -> B1 == \A2 -> B2` iff `A1 == A2` and `B1 == B2`.
- `Maybe<T1> == Maybe<T2>` iff `flatten(T1) == flatten(T2)` (see §4.1).

### 3.4 Polymorphism and Type Inference

- v1 supports **plain parametric polymorphism** (Hindley-Milner style) via type parameters `<T, U, ...>` on `fn`, `type`, `struct`, `enum`, and (where instantiated by the caller) `query` and `modify`.
  - A generic function `fn paginate<R>(q: rel R, n: int, off: int) -> rel R` works for any record type `R` because `rel R` constrains `R` to be a record type without inspecting its fields.
  - v1 does **not** include **row polymorphism** (generic helpers that require, add, or drop specific fields on an open record type). All record-type field accesses and record updates must operate on a known record type.
- **Type inference**:
  - `let`, `var`, `if let`, and `for` binding types are inferred when omitted.
  - Lambda parameters (`fn(x) -> ...`) and callback parameters (`\r -> ...`) have their types inferred from context (e.g. `rel.filter(\r -> ...)` immediately binds `r: R`).
  - Generic type arguments at function call sites are inferred from the argument types (and return context where needed).
  - Inline type ascription `(e : T)` (available in both script and query phases) is a pure compile-time check/hint with no runtime cast or conversion; `e` must unify with `T` (including implicit widening `U -> Maybe<U>`). It disambiguates unconstrained expressions such as `(unknown : Maybe<string>)` or `([] : List<int>)` without annotating an enclosing `let` or `query`.
  - Top-level `fn`, `query`, and `modify` parameter types must be explicitly annotated.
  - All return types (`fn`, `query`, `modify`, `script_lambda`, and `query_callback`) are optional and inferred when omitted; every `return` statement and the trailing block expression must unify to a single type (a block with no trailing expression and no `return expr;` infers `()`). An explicit `-> type_expr` may be supplied to pin the contract, and is required when the return type is otherwise ambiguous or for polymorphically recursive `fn`s (monomorphically recursive and mutually recursive `fn`s are inferred normally).
- **Branch unification**: All arms of an `if`/`else` or `match` expression must unify to a single type (including matching record schemas when returning `rel R`, `First<R>`, `One<R>`, `mod rel R`, `mod First<R>`, or `mod One<R>`, and widening `T` to `Maybe<T>` when another arm has type `Maybe<T>`).

### 3.5 Single-Parameter Functions & Tuple Desugaring

Every script `fn` takes a single argument:
- `fn f() -> R { ... }` has type `fn(()) -> R`; called as `f()`.
- `fn f(x: T) -> R { ... }` has type `fn(T) -> R`; called as `f(e)`.
- `fn f(x: A, y: B) -> R { ... }` has type `fn((A, B)) -> R`; called as `f(e1, e2)` or `f(pair)` where `pair: (A, B)`.
- A function taking a 1-tuple is declared `fn f((x,): (A,)) -> R` and called as `f((e,))`.

### 3.6 Record Updates (Value-Level and Type-Level)

Given a base record expression `base` of record type $M$ (a finite map from field names to column types) and an update block `{ c_1, ..., c_k }`:

First, partition the clauses into:
- **Removals**: $D = \{ f \mid \text{clause } \texttt{-}f \}$
- **Renames**: $N = \{ (f, g) \mid \text{clause } f \texttt{ => } g \}$
- **Assignments**: $A = \{ (g, e) \mid \text{clause } g\texttt{: }e \text{ or shorthand } r\texttt{.}g \}$

**Simultaneous semantics**: Every expression $e$ in $A$ is evaluated against the enclosing scope where `base` is unchanged (clauses do not see each other's additions, removals, or renames).

**Static validity rules** (all violations are compile-time errors):
1. **Valid sources**: For every $f \in D$ and every $(f, g) \in N$, $f \in \mathrm{dom}(M)$.
2. **Unique sources**: No field $f$ may be removed twice, renamed twice, or both removed and renamed.
3. **Unique targets**: All target names across $N$ (the $g$'s) and $A$ (the $g$'s) must be pairwise distinct. (For example, `{a => c, b => c}`, `{c: 1, c: 2}`, and `{a => c, c: 1}` are all errors.)
4. **No accidental rename clobber**: For every rename $(f, g) \in N$, if $g \in \mathrm{dom}(M)$, then $g$ must itself be vacated — i.e., $g \in D$ or $g = f$ or there exists $(g, h) \in N$. (Thus `{a => b, b => a}` is valid and swaps `a` and `b`, whereas `{a => b}` when `b` is still present and untouched is an error.)
5. **Valid column types**: Every expression $e$ in $(g, e) \in A$ must have a valid database column type.

**Resulting record type $M'$**:
Let $S_{\text{moved}} = D \cup \{ f \mid (f, g) \in N \}$ and $T_{\text{assigned}} = \{ g \mid (g, e) \in A \}$.
- Start with all $(f, M[f])$ where $f \in \mathrm{dom}(M) \setminus (S_{\text{moved}} \cup T_{\text{assigned}})$.
- Add $(g, M[f])$ for every $(f, g) \in N$.
- Add $(g, \mathrm{type}(e))$ for every $(g, e) \in A$ (**overwrites** $M[g]$ if $g \in \mathrm{dom}(M)$).

**Type-level record updates** `BaseType { ... }` follow the exact same rules, with types in place of expressions $e$.

**Record literals** `{ i_1, ..., i_k }` follow the same rules as `{} { ... }` with only assignments $A$ (duplicate field names are a compile-time error; every field must have a valid column type). Bare identifier shorthand `id` (sugar for `id: id`) is accepted alongside explicit `id: e` and projection shorthand `r.id` in `record_lit`, as well as in `suite` `db`/`seed` rows and script-phase record literals inside `suite` `test` blocks (see [SYNTAX.md](./SYNTAX.md) §7.6 for single-field `{ id, }` disambiguation in script `expr` position).

### 3.7 Relations & Ordering

A relation of type `rel R` denotes a **finite multiset (bag)** of records of type `R` paired with an ordering state:
- **Unordered**: Rows have no guaranteed order. (Base tables are always unordered.)
- **Ordered**: Rows are arranged in a deterministic sequence established by `sort` (ties remain unspecified unless broken by subsequent sort keys).

Ordering is a **semantic property**, not part of the static type `rel R` (so an `if` branch may return a sorted relation while `else` returns an unsorted relation of the same schema; the resulting relation is unordered unless both branches are ordered). Each operation in §6 specifies whether it establishes, preserves, or resets ordering.

---

## 4. Nullability & Three-Valued Logic

SQL's `NULL` is named **`unknown`** in rpcql, and nullable types are written **`Maybe<T>`**.

### 4.1 Flattening

`Maybe` is **idempotent**:

```text
Maybe<Maybe<T>>  ≡  Maybe<T>
```

Writing or producing `Maybe<Maybe<T>>` (for example, via a `left_join` on an already-nullable column, or instantiating `Maybe<T>` with `T = Maybe<int>`) automatically flattens to `Maybe<T>`. This matches SQL's single `NULL` representation without requiring hidden presence-flag columns.

*(Note: Because of flattening, a `left_join` on an already-nullable column `c` cannot distinguish "right row did not match" from "right row matched with `c = unknown`" using `c` alone. Check a non-null key column from the right table, e.g. `is_unknown(r.right_id)`, to detect an unmatched row.)*

For any record type $R = \{ f_1: T_1, \dots, f_n: T_n \}$, define:

```text
Nullable(R) = { f_1: Maybe<T_1>, ..., f_n: Maybe<T_n> }
```

### 4.2 Widening and Narrowing

- **Implicit widening**: Any value of type `T` implicitly widens to `Maybe<T>`. For example, `let x: Maybe<int> = 5;` and `r.age == 20` (where `r.age: Maybe<int>`) are valid.
- **No implicit narrowing**: A `Maybe<T>` never implicitly converts to `T`. Narrow explicitly using:
  - `a ?? b` (coalesce): if `a` is not `unknown`, evaluates to `a`'s inner value; otherwise evaluates to `b`.
    - `Maybe<T> ?? T -> T`
    - `Maybe<T> ?? Maybe<T> -> Maybe<T>`
    - `T ?? T -> T` (always evaluates to `a`)
    - Precedence: `??` is right-associative and binds looser than arithmetic (`a + b ?? 0` is `(a + b) ?? 0`), and cannot be mixed unparenthesized with `||`, `&&`, or comparisons (`==`, `!=`, `<`, `<=`, `>`, `>=`, `in`); add parentheses in both script and query expressions (see [SYNTAX.md](./SYNTAX.md) §7.1).
  - `is_unknown<T>(e: Maybe<T>) -> bool` (built-in function, available in both script and query phases): returns plain `bool` (`true` if `e` is `unknown`, `false` otherwise; never `unknown`). Negate with `!is_unknown(e)`. (By implicit widening, passing a non-`Maybe` `T` is also accepted and evaluates to `false`.)
  - `if let` and `let ... else` (script phase only): accept any `match_pattern` (see §5.2). When the scrutinee has type `Maybe<T>` and the pattern does not match `unknown` (i.e. is not `unknown`, `_`, or an or-pattern containing `unknown`), they match the non-`unknown` inner value of type `T`.

The literal `unknown` has type `Maybe<T>` for an inferred `T`. If `T` cannot be inferred from context, it is a compile-time error.

### 4.3 Operator Lifting & Kleene 3VL

- **Arithmetic & unary `-`**: If either operand is `Maybe<T>`, the operator returns `Maybe<R>` and yields `unknown` whenever any operand is `unknown`.
- **Comparisons (`==`, `!=`, `<`, `<=`, `>`, `>=`)**:
  - **Outer `Maybe` lifting** (both phases):
    - `(T, T) -> bool`
    - `(Maybe<T>, T)`, `(T, Maybe<T>)`, `(Maybe<T>, Maybe<T>)` -> `Maybe<bool>`
    - Yields `unknown` whenever either outer operand is `unknown`. In particular, `unknown == unknown` is `unknown`, **not** `true`. Use `is_unknown` to test for `unknown`.
  - **Query-phase `==` and `!=`**: Strictly restricted to equatable scalars (and `Maybe<scalar>`) with 3VL.
  - **Script-phase `==` and `!=` (structural equality on composites)**: In addition to equatable scalars and `*T` pointers (which compare by pointer identity without dereferencing their pointee), `==` and `!=` are allowed on `()` (unit), tuples, `List<T>`, nominal `struct`s, nominal `enum`s, and (inside `suite` `test` blocks) anonymous records and materialized nominal `struct`s/`enum`s whose inner types are recursively equatable:
    - **2-valued nested semantics**: For non-`Maybe` composites, the result is plain `bool`. Inside a composite, nested `unknown` values use 2-valued equivalence: `unknown == unknown` is `true`, and `unknown == v` (for non-`unknown` `v`) is `false`; `!=` is `!eq`. Scalar leaves use host runtime scalar equality (`HostRuntime::Scalar`'s `PartialEq`), and `*T` leaves compare by pointer identity without dereferencing their pointee. (For example, `S { x: unknown } == S { x: unknown }` returns `bool` `true`.)
    - **Outer `Maybe` lifting**: Still follows the rule above — `(Maybe<T>, T)`, `(T, Maybe<T>)`, and `(Maybe<T>, Maybe<T>)` return `Maybe<bool>` and yield `unknown` if either outer operand is `unknown`.
    - **Materialized values in `suite` tests**: `==` and `!=` check materialized nominal `struct`/`enum` fields under their materialized types (e.g. `rel R` as `List<R>`). When the left operand contains a materialized nominal type, the right operand is checked against it so `overview == CatalogOverview { ... }` works directly.
    - **Rejected at compile time**: `rel`, `First`, `One`, `mod`, `fn`, `\`, non-equatable scalars (e.g. `json`), and generic type parameters (`T`) are rejected (including when nested inside composites, unless behind `*T` or materialized in a `suite` test). Distinct nominal `struct` or `enum` types do not unify.
  - **Ordering (`<`, `<=`, `>`, `>=`)**: Strictly restricted to orderable scalars (and `Maybe<scalar>`).
- **List membership (`x in xs`)** (available in both script and query phases):
  - `x` has type `T` or `Maybe<T>` (where `T` is a scalar type supporting `==`), and `xs` has type `List<T>` or `List<Maybe<T>>` (in `qexpr`, `xs` may be a captured script list or an inline scalar list literal `[e1, e2, ...]`; captured lists are bound as query parameters, e.g. SQL `IN ($1, ...)` or `= ANY($1)`).
  - Returns `bool` if neither `x` nor `xs`'s element type is `Maybe<...>`, and `Maybe<bool>` otherwise.
  - Semantics match SQL `IN` (the Kleene 3VL disjunction `x == e_1 || ... || x == e_n`):
    - **Empty list**: always `false` (even when `x` is `unknown`, lowering cleanly to SQL `FALSE`).
    - Otherwise: `true` if `x` is not `unknown` and equals at least one non-`unknown` element; `unknown` if no element equals `x` and either `x` is `unknown` or `xs` contains `unknown`; `false` otherwise.
    - Negate with `!(x in xs)` (following Kleene 3VL `!`).
- **Logical operators (`&&`, `||`, `!`)**:
  - If all operands are plain `bool`, the result is plain `bool`.
  - If any operand is `Maybe<bool>`, the result is `Maybe<bool>` following SQL / Kleene strong three-valued logic:

| `a` | `b` | `a && b` | `a \|\| b` | `!a` |
| --- | --- | --- | --- | --- |
| `true` | `true` | `true` | `true` | `false` |
| `true` | `false` | `false` | `true` | `false` |
| `true` | `unknown` | `unknown` | `true` | `false` |
| `false` | `true` | `false` | `true` | `true` |
| `false` | `false` | `false` | `false` | `true` |
| `false` | `unknown` | `false` | `unknown` | `true` |
| `unknown` | `true` | `unknown` | `true` | `unknown` |
| `unknown` | `false` | `false` | `unknown` | `unknown` |
| `unknown` | `unknown` | `unknown` | `unknown` | `unknown` |

### 4.4 Equivalence vs. Equality

Consistent with SQL, `unknown` is treated as **equivalent to `unknown`** (distinctness / grouping semantics, i.e. SQL `IS NOT DISTINCT FROM`) in:
- `group_by` (all rows with `unknown` in a grouping key fall into the same group)
- `distinct` (multiple `unknown` values collapse to one)
- `union`, `intersect`, `except` (duplicate/matching `unknown` values match)

In contrast, scalar and outer-`Maybe` `==` / `!=` (including all `==` / `!=` in `filter`, `join` predicates, and `if`) use 3VL equality (§4.3). Nested `unknown` values inside script-phase composite equality (§4.3) likewise use 2-valued equivalence (`unknown == unknown` is `true`).

### 4.5 Conditionals with `Maybe<bool>`

- **Script phase**: The condition of `if` and `while` **must** have plain type `bool`. Passing `Maybe<bool>` is a compile-time error; convert explicitly (e.g. `cond ?? false`).
- **Query phase**: The condition of `if cond { a } else { b }` may have type `bool` or `Maybe<bool>`. It evaluates to `a` when `cond` is `true`, and to `b` when `cond` is `false` or `unknown` (matching SQL `CASE WHEN cond THEN a ELSE b END`). Both `a` and `b` must unify to the same type `T` (widening `U` to `Maybe<U>` if the other branch is `Maybe<U>`).

---

## 5. Script-Phase Semantics

### 5.1 Evaluation Order

- Expressions, function arguments, tuple/list elements, and struct literal fields evaluate strictly **left-to-right**.
- **Short-circuiting** (script phase):
  - `a && b`: if `a` is `false`, returns `false` without evaluating `b`.
  - `a || b`: if `a` is `true`, returns `true` without evaluating `b`.
  - `a ?? b`: if `a` is not `unknown`, returns `a`'s value without evaluating `b`.
  - *(In the query phase, the host SQL engine's evaluation order applies; queries should not rely on short-circuiting to prevent runtime errors like division by zero.)*

### 5.2 Control Flow

- `if let pat = e { then_block } else { else_block }` (script phase only): accepts any `match_pattern` (with optional `else`, defaulting to `{}`). If `e` has type `Maybe<T>` and `pat` is not `unknown`, `_`, or an or-pattern containing `unknown`, it desugars to `match e { unknown => else_block, pat => then_block, _ => else_block }`; otherwise it desugars to `match e { pat => then_block, _ => else_block }`.
- `let pat = e else { diverge_block };` (script phase only): accepts any `match_pattern` (with the same `Maybe<T>` non-`unknown` handling as `if let`). If `e` matches `pat`, its bindings are introduced as immutable (`let`) variables in the enclosing block for all subsequent statements. Otherwise, `diverge_block` executes. `diverge_block` **must diverge** on every control-flow path (ending in `return`, `break`, `continue`, an exhaustive `match` on an empty `enum`, or a conditional/match whose every branch diverges); a `diverge_block` that can fall through is a compile-time error.
- `for pat in list_expr { body }`: evaluates `list_expr` (must have type `List<T>`) once, then iterates its elements in order, binding `pat` for each element. Evaluates to `()`.
- `while cond { body }`: repeatedly evaluates `cond: bool` and executes `body` while `true`. Evaluates to `()`.
- `break` exits the innermost enclosing `while` or `for` loop. `continue` advances to the next iteration of the innermost loop. Using either outside a loop is a compile-time error.
- `return expr` exits the enclosing `fn`, `query`, or `modify` (or `script_lambda`) immediately with `expr`. Bare `return;` returns `()`.
- `match scrutinee { arm1, arm2, ... }` (script phase only):
  - Evaluates `scrutinee` once, then tests arms strictly **top-to-bottom**. The first matching arm evaluates its body, which becomes the value of the `match` expression.
  - **Exhaustiveness**: Every `match` must be statically exhaustive (compile-time error if any possible value of the scrutinee's type is uncovered): all variants of an `enum`, both `true` and `false` for `bool`, `unknown` plus exhaustive coverage of `T` for `Maybe<T>`, component-wise for tuples/structs, and a catch-all (`_` or `IDENT`) for open scalar types (`int`, `float`, `string`, etc.). A `match` on an empty `enum` is exhaustive with zero arms. Guarded arms do **not** count toward exhaustiveness.
  - **Match guards**: An arm may include an optional `if guard_expr` between the pattern and `=>` (in an or-pattern `p1 | p2 if cond`, the guard applies to the entire `match_pattern`). `guard_expr` must have plain type `bool` (not `Maybe<bool>`). When the pattern matches, `guard_expr` is evaluated with the pattern's immutable bindings in scope; if `true`, the arm body executes, and if `false`, matching falls through to the next arm.
  - **Pattern bindings**: Variables bound by a pattern are immutable (`let`-like) and scoped to that arm's body. Duplicate binding names within a single pattern (e.g. `(x, x)`) are a compile-time error. In an or-pattern `p1 | p2`, both sides must bind the exact same set of variable names with identical types.
  - **Struct / struct-variant patterns**: Field names must exist on the struct or variant; all omitted fields are a compile-time error unless `..` is present. Shorthand `f` is equivalent to `f: f`.
  - **Tuple-variant patterns**: `type_path` must be qualified (`Enum::Variant`) and match the variant's arity.
  - **Literal matching**: Uses value equivalence rather than 3VL `==` (a pattern either matches or does not; it never produces `unknown`).
  - **Matching `Maybe<T>`**: `unknown` matches only `unknown`; value patterns (literals, tuples, structs, enum variants) match only non-`unknown` inner values of type `T`; `_` and `IDENT` match any remaining value. If the top-level scrutinee has type `Maybe<T>` and an earlier **unguarded** arm already contains a top-level `unknown` pattern (including inside an or-pattern), a subsequent top-level `IDENT` binds the narrowed type `T`; otherwise it binds `Maybe<T>`.

  ```rust
  enum SortBy { Name, CreatedAt, Custom { ascending: bool } }

  let sorted = match opts.sort_by {
      SortBy::Name => q.sort(:name asc),
      SortBy::CreatedAt => q.sort(:created_at desc),
      SortBy::Custom { ascending: true } => q.sort(:id asc),
      SortBy::Custom { ascending: false } => q.sort(:id desc),
  };

  // Matching Maybe<T>: `n` narrows to `int` after `unknown` is handled.
  match opts.limit {
      unknown => sorted,
      0 => sorted.limit(0),
      n => sorted.limit(n),
  }
  ```

### 5.3 Relation Variable Reuse

A `rel R` value represents a query expression, not a materialized result. If a script binds `let q = ...;` and references `q` more than once (e.g. in a self-join or `union`), it has the semantics of **logical duplication** of the query expression. A compiler backend may either inline `q` or emit a shared SQL `WITH` (CTE) clause, since queries are read-only and execute against a single database snapshot.

### 5.4 Built-In Functions

Because scripts do not have method syntax, core operations are provided as free functions:

| Signature | Phases | Behavior |
| --- | --- | --- |
| `cast(x: S, T) -> T` | script, query | Explicitly converts a scalar `S` (or `Maybe<S>` → `Maybe<T>`) to a dialect scalar type `T` (evaluated by `HostRuntime::eval_cast` in script phase; lowers to SQL `CAST(... AS ...)` in queries) |
| `is_unknown<T>(x: Maybe<T>) -> bool` | script, query | `true` iff `x` is `unknown` (lowers to SQL `IS NULL` in queries) |
| `len<T>(xs: List<T>) -> int` | script | Number of elements in `xs` |
| `is_empty<T>(xs: List<T>) -> bool` | script | `true` iff `len(xs) == 0` |
| `append<T>(xs: List<T>, x: T) -> List<T>` | script | Returns a new list with `x` appended at the end |
| `concat<T>(xs: List<T>, ys: List<T>) -> List<T>` | script | Returns a new list with elements of `xs` followed by `ys` |

- **`cast` target lookup & invalid inputs**: The target `T` in `cast(x, T)` resolves user `type` aliases before dialect scalar names (matching type annotations in §3.3). In script phase, `HostRuntime::eval_cast` is strict and rejects invalid inputs; in query phase, `cast` lowers directly to the host engine's SQL `CAST`, so invalid-input handling follows the host engine (for example, `cast("abc", int)` errors on PostgreSQL but may return `0` on SQLite, MySQL, and MariaDB).
- **List builtins vs. dialect scalar functions**: The list builtins (`len`, `is_empty`, `append`, `concat`) are script-only. Inside query expressions, dialects are consulted via `Dialect::scalar_fn_sig` first, so a dialect may expose a query-phase scalar function with the same name (for example, MySQL and MariaDB `concat(text, text)`).

---

## 6. Query-Phase Operations

Throughout this section, `r` denotes a record, `R`, `R1`, `R2`, `S` denote record types, and `Bool3` stands for either `bool` or `Maybe<bool>`.

### 6.1 `filter`

```text
q.filter(pred)
```
- **Type**: `q: rel R`, `pred: \R -> Bool3` $\implies$ `rel R`.
- **Semantics**: Keeps every record `r` in `q` for which `pred(r)` evaluates to `true` (preserving multiplicity). Records yielding `false` or `unknown` are dropped.
- **Order**: Preserved.

### 6.2 `map`

```text
q.map(proj)
```
- **Type**: `q: rel R`, `proj: \R -> S` $\implies$ `rel S`.
- **Semantics**: Replaces each record `r` in `q` with `proj(r)` (preserving multiplicity; duplicates are not removed).
- **Order**: Preserved.

### 6.3 Joins (`inner_join`, `left_join`, `right_join`, `outer_join`)

All four join operations share the same two forms (default flat merge, or explicit projection):

```text
q1.<join>(q2, pred)
q1.<join>(q2, pred, proj)
```

Let `q1: rel R1`, `q2: rel R2`, and `pred: \(R1, R2) -> Bool3`. (Note that `pred` always receives the un-lifted input types `R1` and `R2`, because it evaluates candidate pairs of actual rows. A pair matches iff `pred(r1, r2)` evaluates to `true`.)

| Operation | Matched pair `(r1, r2)` | Unmatched `r1` | Unmatched `r2` | Projected callback param type |
| --- | --- | --- | --- | --- |
| `inner_join` | emitted | dropped | dropped | `(R1, R2)` |
| `left_join` | emitted | emitted with `r2 = all unknown` | dropped | `(R1, Nullable(R2))` |
| `right_join` | emitted | dropped | emitted with `r1 = all unknown` | `(Nullable(R1), R2)` |
| `outer_join` | emitted | emitted with `r2 = all unknown` | emitted with `r1 = all unknown` | `(Nullable(R1), Nullable(R2))` |

- **2-argument form (default flat merge)**:
  - **Auto-merged equi-join keys ($C$)**: When `pred` is an inline callback of the form `\(p1, p2) -> body` (where `p1` and `p2` are distinct identifiers, with or without an explicit type annotation), define the **merged key set** $C$ as the set of field names $f \in \mathrm{dom}(R_1) \cap \mathrm{dom}(R_2)$ such that:
    1. `body` contains a top-level `&&`-conjunct (ignoring enclosing parentheses) of the exact syntactic form `p1.f == p2.f` or `p2.f == p1.f`, and
    2. `R1[f]` and `R2[f]` share the same underlying non-`Maybe` scalar type `T` (i.e. each is either `T` or `Maybe<T>`).
    
    Predicates inside `||`, `!`, or `if`, non-equality predicates (`!=`, `<`, ...), and non-inline predicate expressions (such as an extracted `\(l, r) -> ...` variable or helper function) do not contribute to $C$ (since they do not statically guarantee `r1.f == r2.f` for every matched row). Auto-merging applies only to inline `\(p1, p2) -> body` predicates; otherwise $C = \emptyset$.
  - **Static requirement**: $(\mathrm{dom}(R_1) \cap \mathrm{dom}(R_2)) \subseteq C$. Every shared field name must be auto-merged via $C$; any other colliding field name (for instance, `created_at` present on both sides when joining only on `user_id`) is a compile-time error — rename it with `map` first, or supply the 3rd `proj` argument.
  - **Merged field value and type**: Each $f \in C$ appears **once** in the output record (equivalent to SQL `JOIN ... USING (f)`), with value `COALESCE(r1.f, r2.f)` and tight result type (where `T` is the shared underlying non-`Maybe` type):

    | Operation | Merged value for $f \in C$ | Merged type for $f \in C$ |
    | --- | --- | --- |
    | `inner_join` | `r1.f` (equals `r2.f`) | `T` (both sides are guaranteed non-`unknown` for `==` to hold) |
    | `left_join` | `r1.f` | `R1[f]` |
    | `right_join` | `r2.f` | `R2[f]` |
    | `outer_join` | `r1.f ?? r2.f` (coalescing `L[f]` and `U[f]`) | `T` if both `R1[f]` and `R2[f]` are `T`, else `Maybe<T>` |

  - **Result type**: `rel ((L \ C) ∪ (U \ C) ∪ M_C)`, where `(L, U)` is the pair in the table above and `M_C` maps each $f \in C$ to its merged type.

  ```rust
  // Valid without a projection callback: `user_id` is merged automatically.
  // Assuming `users: rel {user_id: int, name: string}` and
  // `orders: rel {user_id: int, amount: int}`, the result is:
  // `rel {user_id: int, name: string, amount: Maybe<int>}`.
  users.left_join(orders, \(u, o) -> u.user_id == o.user_id)

  // Also works with compound keys and extra filters:
  a.inner_join(b, \(x, y) -> x.tenant_id == y.tenant_id && x.id == y.id && y.active)
  ```
- **3-argument form (explicit projection)**:
  - `proj: \(L, U) -> S`. Auto-merging is not applied; `r1` and `r2` remain separate so `proj` can inspect both sides independently. Field name collisions between `R1` and `R2` are permitted.
  - **Result type**: `rel S`.
- **Multiplicity**: Standard SQL bag-join multiplicity (if a row `r1` matches `m` copies of `r2`, the pair is emitted `m` times).
- **Order**: Reset to **unordered**.

### 6.4 `cross_join`

```text
q1.cross_join(q2)
q1.cross_join(q2, proj)
```
- **Type**: Equivalent to `q1.inner_join(q2, \(r1, r2) -> true)` (or with `proj`). Default form requires $\mathrm{dom}(R_1) \cap \mathrm{dom}(R_2) = \emptyset$ and produces `rel (R1 ∪ R2)`; projected form takes `proj: \(R1, R2) -> S` and produces `rel S`.
- **Semantics**: Cartesian product of the multisets `q1` and `q2`.
- **Order**: Reset to **unordered**.

### 6.4b `filter_join` and `exclude_join`

```text
q1.filter_join(q2, pred)
q1.exclude_join(q2, pred)
```

Let `q1: rel R1`, `q2: rel R2`, and `pred: \(R1, R2) -> Bool3`. Both forms take exactly 2 arguments (no projection callback) and return **`rel R1`** (columns from `q2` are never emitted, so shared field names between `R1` and `R2` do not collide).

- **`filter_join`** (semi-join, lowered to `WHERE EXISTS (SELECT 1 FROM ... WHERE ...)`): keeps a row `r1` from `q1` iff there exists at least one row `r2` in `q2` such that `pred(r1, r2)` evaluates to `true`.
- **`exclude_join`** (anti-join, lowered to `WHERE NOT EXISTS (SELECT 1 FROM ... WHERE ...)`): keeps a row `r1` from `q1` iff there is no row `r2` in `q2` such that `pred(r1, r2)` evaluates to `true`.
- **3VL (`unknown`)**: `unknown` counts as **not matching**. A row in `q2` whose predicate evaluates to `unknown` does not suppress rows in `exclude_join` (unlike SQL `NOT IN`), and `filter_join` and `exclude_join` are exact complements.
- **Multiplicity**: Preserves `q1`'s multiplicity without duplicating rows when multiple rows of `q2` match.
- **Order**: Preserved (retains `q1`'s order, matching `filter`). During SQL lowering, `ORDER BY` stays flat on the outer query when no order barrier (`limit`, `offset`, `distinct`, `window`, or shared CTE) sits between `sort` and `filter_join`/`exclude_join`; when a barrier precedes it, `q1` stays wrapped in a subquery/CTE and the outer query re-emits `ORDER BY`, threading sort keys through (including hidden aliases for keys projected away or overwritten by `map` or `window`).
- **Modifications**: Like `filter`, `filter_join` and `exclude_join` preserve the base-table origin and count as filtering the target, so they may be chained freely before `.update(...)` and `.delete()`.

### 6.5 `group_by`

```text
q.group_by(:k1, :k2, ..., \r -> proj)
```
- **Type**: `q: rel R`. Every `ki` must be a distinct field in `R` (missing or duplicate key fields are compile-time errors). `proj` is checked in an **aggregate context** with grouping key set $K = \{k_1, \dots, k_m\}$ and row type `R`, and must produce a record type `S` $\implies$ `rel S`.
- **Aggregate context typing rules** (for a callback parameter `r: R` and key set $K$):
  - At the **group level** (outside any aggregate function call):
    - `r.k` is valid only if $k \in K$, and has type `R[k]`. Referencing `r.f` for $f \notin K$ directly is a compile-time error.
    - Calling an aggregate function `agg(e)` is valid; its argument `e` is checked at the **row level**.
    - Operators, literals, `if`/`else`, record literals/updates, captured script variables, host scalar functions, and captured `\T -> U` callbacks (when passed only group-level arguments) remain valid and combine group-level values.
  - At the **row level** (inside an aggregate function argument):
    - `r.f` is valid for **any** field $f \in \mathrm{dom}(R)$, with type `R[f]`.
    - Calling another aggregate function (nested aggregation, e.g. `sum(max(r.x))`) is a compile-time error.
  - Using `r` as the base of a record update `r { ... }` at the group level is valid only if all retained fields belong to $K$.
- **Semantics**: Partitions `q` into maximal non-empty groups whose records have pairwise-equivalent values on all fields in $K$ (with `unknown` equivalent to `unknown`). Emits one record `proj(group)` per group.
  - **Empty input**: If `q` is empty, produces **0 rows**.
- **Order**: Reset to **unordered**.

#### Standard Aggregate Functions

| Function | Argument | Return Type | Semantics (over a group of records) |
| --- | --- | --- | --- |
| `count()` | none | `int` | Total number of records in the group (`0` if empty) |
| `count(e)` | `T` or `Maybe<T>` | `int` | Number of records where `e` is not `unknown` (`0` if none) |
| `count_distinct(e)` | `T` or `Maybe<T>` | `int` | Number of distinct non-`unknown` values of `e` (`0` if none) |
| `sum(e)` | numeric `N` / `Maybe<N>` | `Maybe<N>` | Sum of non-`unknown` values (`unknown` if none) |
| `avg(e)` | numeric `N` / `Maybe<N>` | `Maybe<F>` | Arithmetic mean of non-`unknown` values (`unknown` if none; `F` is host engine's float/decimal avg type) |
| `min(e)` | orderable `T` / `Maybe<T>` | `Maybe<T>` | Minimum non-`unknown` value (`unknown` if none) |
| `max(e)` | orderable `T` / `Maybe<T>` | `Maybe<T>` | Maximum non-`unknown` value (`unknown` if none) |

Host engines may expose additional aggregate functions.

### 6.6 `aggregate`

```text
q.aggregate(\r -> proj)
```
- **Type**: `q: rel R`. `proj` is checked in the same aggregate context as `group_by` with empty key set $K = \emptyset$ (so no `r.f` may appear outside an aggregate function), and must produce a record type `S` $\implies$ `rel S`.
- **Semantics**: Aggregates the entire relation `q` as a single group and emits **exactly 1 row**.
  - **Empty input**: If `q` is empty, produces **1 row** (e.g. `count()` yields `0`; `sum`/`avg`/`min`/`max` yield `unknown`), matching SQL `SELECT agg(...) FROM empty`.
- **Order**: Reset to **unordered** (trivially 1 row).

### 6.6b `window`

```text
q.window(partition(:k1, ...), sort(:s1 desc, ...), rows(..=@), \r -> proj)
```
Each of `partition(...)`, `sort(...)`, and `rows(...)` / `range(...)` is optional (at most one of each, in any order) before the inline `query_callback` literal `\r -> proj`. `partition`, `sort`, `rows`, and `range` are contextual identifiers inside `window(...)`.

- **Type**: `q: rel R`. `proj` must produce a record type `S` $\implies$ `rel S`. Unlike `group_by`, all columns of `r` remain directly accessible. Returning a record update `r { ... }` preserves the input's `Implicit`/`Explicit` projection shape; returning a record literal `{ ... }` produces an `Explicit` shape.
- **Window frame bounds** (`rows` / `range` with `@`-relative inclusive `..=`):
  - Omitted start $\implies$ `UNBOUNDED PRECEDING`; omitted end $\implies$ `UNBOUNDED FOLLOWING`.
  - `@` $\implies$ `CURRENT ROW`; `@-N` $\implies$ `N PRECEDING`; `@+N` $\implies$ `N FOLLOWING` (non-negative integer literal; `@-0` and `@+0` normalize to `CURRENT ROW`).
  - Examples: `rows(..=@)` (running up to current row), `rows(..=@-1)` (strictly prior rows), `rows(@..=)` (current row to end), `rows(@-2..=@+2)` (5-row sliding window), `rows(..=)` (entire partition).
  - Reversed frames where start follows end (e.g. `rows(@-1..=@-3)` or `rows(@..=@-1)`) are a compile-time error.
  - `range` frames with an explicit offset (`@-N` / `@+N`) require a single numeric `sort(...)` key.
  - When omitted, SQL's default frame applies: the entire partition when `sort(...)` is absent, or `RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW` when `sort(...)` is present.
- **Allowed functions**:
  - Standard aggregates (`count`, `sum`, `avg`, `min`, `max`) and dialect custom aggregates work without requiring `sort(...)`. (`count_distinct` is rejected inside `window`.)
  - Order-sensitive window functions **require** a `sort(...)` clause: `row_number() -> int`, `rank() -> int`, `dense_rank() -> int`, `ntile(n: int) -> int`, `percent_rank() -> float`, `cume_dist() -> float`, `lag(x [, offset [, default]])`, `lead(x [, offset [, default]])`, `first_value(x) -> Maybe<T>`, `last_value(x) -> Maybe<T>`, `nth_value(x, n: int) -> Maybe<T>`.
  - `lag` and `lead` return `Maybe<T>` unless both `x` and `default` are non-`Maybe`, in which case they return `T`. Negative literal offsets (such as `lag(x, -1)` or `lead(x, -1)`) are rejected at compile time (use `lead` instead of a negative `lag`, and vice versa).
  - Nesting window or aggregate calls inside another window or aggregate call (e.g. `sum(row_number())`, `lag(sum(x), 1)`) is a compile-time error; chain `.window(...).window(...)` instead.
- **Order**: Preserves no guaranteed output order; follow with `.sort(...)` if a specific final row order is needed.

### 6.7 `sort`

```text
q.sort(key1, key2, ...)
```
Each `keyi` has the form `:field [asc | desc] [unknowns_first | unknowns_last]`.

- **Type**: `q: rel R`. Every `field` must exist in `R` and have an orderable column type (defined by the host engine) $\implies$ `rel R`.
- **Defaults**:
  - Direction defaults to `asc`.
  - Unknown placement defaults to `unknowns_last` for `asc`, and `unknowns_first` for `desc` (matching SQL/PostgreSQL conventions). Specify explicitly for full cross-engine clarity.
- **Semantics**: Orders records lexicographically by `key1`, then `key2`, etc. Records that tie on all keys have unspecified relative order (sorting is not guaranteed to be stable).
- **Order**: Establishes **ordered** (replacing any prior order).

### 6.8 `limit` and `offset`

```text
q.limit(n)
q.offset(n)
```
- **Type**: `q: rel R`, `n: int` (script expression) $\implies$ `rel R`.
- **Runtime check**: If `n < 0`, raises a script-phase runtime error.
- **Semantics**:
  - `limit(n)` retains at most the first `n` records (`n == 0` yields an empty relation).
  - `offset(n)` discards the first `n` records (if `n >= |q|`, yields an empty relation).
  - When `q` is **unordered**, which `n` records are retained or discarded is unspecified (matching SQL `LIMIT`/`OFFSET` without `ORDER BY`).
- **Order**: Preserved.

### 6.9 `distinct`

```text
q.distinct()
```
- **Type**: `q: rel R` $\implies$ `rel R`.
- **Semantics**: Eliminates duplicate records so that every distinct record appears with multiplicity `1`. Two records are duplicates iff all corresponding field values are equivalent (with `unknown` equivalent to `unknown`).
- **Order**: Preserved (if ordered, retains the relative order of first occurrences).

### 6.10 Set Operations (`union`, `union_all`, `intersect`, `except`)

```text
q1.union(q2)
q1.union_all(q2)
q1.intersect(q2)
q1.except(q2)
```
- **Type**: `q1: rel R`, `q2: rel R` $\implies$ `rel R`. Both relations must have the **exact same record type `R`** (matching field names and types; field order does not matter).
- **Semantics** (with `unknown` equivalent to `unknown`):
  - `union_all`: Multiset union (sum of multiplicities; preserves duplicates).
  - `union`: Set union (each record present in `q1` or `q2`, multiplicity `1`).
  - `intersect`: Set intersection (each record present in both `q1` and `q2`, multiplicity `1`).
  - `except`: Set difference (each record present in `q1` and not in `q2`, multiplicity `1`).
- **Order**: Reset to **unordered**.

### 6.11 Row Locking (`lock_for_update`, `lock_for_share`)

```text
q.lock_for_update()
q.lock_for_update(nowait)
q.lock_for_update(skip_locked)
q.lock_for_share()
q.lock_for_share(nowait)
q.lock_for_share(skip_locked)
```

- **Type**: Preserves the receiver type `T`, where `T` is `rel R`, `First<R>`, or `One<R>`.
- **Placement & scoping**:
  - Allowed **only** directly inside a `query` entry point (not inside helper `fn`s, closures, `modify` blocks, or `suite` tests). This ensures row locking is always visible at the entry point.
  - **Strictly terminal**: must appear after `limit`, `offset`, `first`, and `one` (e.g. `q.first().lock_for_update()`), and no relational or cardinality operator may be chained after it. Double-locking and locking directly on `distinct`, `group_by`, `aggregate`, `window`, or set operations are rejected at compile time. When `Capabilities::row_lock_outer_join` is `false` (PostgreSQL), locking a query involving an outer join (`left_join`, `right_join`, or `outer_join`) is also rejected at compile time (including through `let` bindings), while `inner_join`, `cross_join`, `filter_join`, and `exclude_join` remain allowed.
- **Modifiers**: `nowait` and `skip_locked` are bare contextual identifiers (not reserved keywords).
- **Transactions**: `rpcql` preserves its explicit transaction model; callers are responsible for wrapping locking queries in `BEGIN`/`COMMIT` (or host driver transactions).
- **Dialect support & lowering** (gated by `Capabilities::row_locking`, `Capabilities::row_lock_share_modifiers`, and `Capabilities::row_lock_outer_join`):
  - **PostgreSQL**: emits `FOR UPDATE` / `FOR SHARE` with optional `NOWAIT` / `SKIP LOCKED`; sets `row_lock_outer_join = false` (PostgreSQL forbids `FOR UPDATE` / `FOR SHARE` on the nullable side of an outer join). Generated SQL wrappers for queries containing row locking are emitted as `VOLATILE` (executing via mutable SPI) rather than `STABLE`.
  - **MySQL (`mysql`, 8+)**: emits `FOR UPDATE` / `FOR SHARE` with optional `NOWAIT` / `SKIP LOCKED`.
  - **MariaDB (`mariadb`, 10.6+)**: emits `FOR UPDATE [NOWAIT | SKIP LOCKED]` and `LOCK IN SHARE MODE` for bare `lock_for_share()`. Passing `nowait` or `skip_locked` to `lock_for_share` is rejected at compile time.
  - **SQLite**: unsupported (`row_locking = false`); rejected at compile time.

---

## 7. Modification-Phase Operations

A **modification expression** is an immutable script-phase value (with value semantics, just like `rel R`) representing a single pending `INSERT`, `UPDATE`, or `DELETE` statement against one base table. Constructing a modification expression does not touch the database; it executes only when returned from a `modify` entry point.

### 7.1 `insert`

```text
table.insert({ col1: expr1, col2: expr2, ... })
table.insert(rel_expr)
table.insert(struct_expr)
table.insert(list_expr)
```

Let `table` be a **base table** imported via `import schema::...` with record type `R`. Calling `.insert(...)` on a derived relation (such as a filtered, mapped, or joined relation) is a compile-time error.

- **Single-row form (`record_lit`)**: Each `expri` is checked as a `qexpr` with no row parameters in scope (only literals, operators, `is_unknown`, host scalar functions, captured script values/callbacks, and type ascriptions). Both projection shorthand (`r.col`) and bare identifier shorthand (`{ id, amount }` for `{ id: id, amount: amount }`) are supported. Lowers to a parameterized `INSERT INTO table (col1, col2, ...) VALUES ($1, $2, ...)`. If `{}` is supplied (valid only when every column is optional), lowers to `INSERT INTO table DEFAULT VALUES`.
- **Query-source form (`rel_expr`)**: `rel_expr` is a script expression of type `rel S` whose column shape is statically **explicit** (see §2.4). Inserts one row per row yielded by `rel_expr` (preserving multiplicity), lowering to `INSERT INTO table (col1, col2, ...) SELECT ...`. (In SQL, `rel_expr` evaluates against the pre-insert snapshot of `table` if `table` is also read by `rel_expr`.)
- **Single-struct form (`struct_expr`)**: `struct_expr` is a script expression of a single nominal script `struct` type `S` (not wrapped in `[...]`) with **at least one field** (obeying the same column validity rules as `List<S>` below; empty structs are rejected at compile time). Its fields are snapshotted during the script phase into bound parameters, lowering to a single-row parameterized `INSERT INTO table (col1, col2, ...) VALUES ($1, $2, ...)`. Works with `.on_conflict(...)`, `.returning(...)`, `.first()`, and `.one()`.
- **Bulk-list form (`list_expr`)**: `list_expr` is a script expression of type `List<S>` where `S` is a script `struct` with at least one field (all fields must satisfy the column validity rules below). Each struct element is snapshotted during the script phase into bound parameters, lowering to `INSERT INTO table (col1, col2, ...) VALUES (...), (...), ...`. If `list_expr` is empty at runtime (`[]`), no SQL statement is executed and the modification evaluates to `0` (for `mod int`), an empty relation (for `mod rel R`), `unknown` (for `mod First<R>`), or a runtime error (for `mod One<R>`). Works with `.on_conflict(...)`, `.returning(...)`, `.first()`, and `.one()`.
- **Column validity rules** (all four forms; violations are compile-time errors):
  1. Every supplied column name `col` must exist in `R`. (Duplicate column names in `record_lit` are a compile-time error per §3.6.)
  2. `col` must **not** be a generated (`GENERATED ALWAYS`) column.
  3. The supplied value's type must unify with `R[col]` (including implicit widening `T -> Maybe<T>`).
  4. Every **required** column of `table` — non-nullable (not `Maybe<T>`), no `DEFAULT`, and not generated — must be supplied.
- **Omitted optional columns**:
  - A column with a `DEFAULT` (nullable or non-nullable) receives its database default value.
  - A nullable column (`Maybe<T>`) without a `DEFAULT` receives `NULL` (`unknown`).
  - Explicitly supplying `unknown` for a nullable column with a `DEFAULT` inserts `NULL`, not the default (matching SQL).
  - Conditional column omission within a single `insert` is intentionally not supported; branch between separate `insert` calls when the set of supplied columns depends on runtime values.
- **Type**: `mod int` (evaluates to the number of inserted rows).

### 7.2 `update`

```text
target.update(updater)
```

- **Target restriction**: `target` must statically resolve to a single imported base table `table` (of record type `R`) with **at least one** `.filter(...)`, `.filter_join(...)`, or `.exclude_join(...)` applied and **no** other relational operations (`map`, other joins, `group_by`, `aggregate`, `sort`, `limit`, `offset`, `distinct`, or set operations). Calling `.update(...)` on an unfiltered base table is a compile-time error to prevent accidental full-table updates; write `table.filter(\_ -> true).update(...)` explicitly when updating every row is intended. Multiple chained predicates are combined with `&&`.
- **Updater (`updater`)**: Must have type `\R -> R`. After script-phase callback inlining, `updater`'s body must reduce to the input row parameter `r` followed by zero or more `record_update` assignment clauses (e.g. `r { status: "sold", featured: false }`, or dynamically composed via `prev(r) { col: val }`).
  - Removals (`-col`), renames (`a => b`), unknown column names, and replacing `r` with a fresh `record_lit` are compile-time errors.
  - Every assigned column `col` must **not** be a generated (`GENERATED ALWAYS`) column, and its assigned expression must unify with `R[col]` (including implicit widening `T -> Maybe<T>`).
  - Simultaneous semantics (§3.6) apply within a `record_update` block: in `r { a: r.b, b: r.a }`, both right-hand sides read the pre-update row (matching SQL `SET a = b, b = a`).
  - Only columns actually assigned appear in the emitted `SET` clause; untouched columns are left unchanged (and not added to the module's referenced schema footprint unless read).
  - **Empty update**: An inline empty updater (`\r -> r` or `\r -> r {}`) is a compile-time error. If a dynamically composed updater assigns zero columns at runtime (for example, a PATCH handler where every optional field is skipped), no `UPDATE` statement is executed and the modification evaluates to `0` (for `mod int`), an empty relation (for `mod rel S`), `unknown` (for `mod First<S>`), or a runtime error (for `mod One<S>`).
- **Type**: `mod int` (evaluates to the driver's native affected-row count: matched rows on PostgreSQL and SQLite, and changed rows on MySQL/MariaDB unless `CLIENT_FOUND_ROWS` is enabled on the caller's connection, so an `UPDATE` whose matched row already has the new values returns `0` on MySQL/MariaDB).

### 7.2b `update_from_join`

```text
target.update_from_join(source, pred, updater)
```

Updates rows of `target` using values joined from another relation `source: rel S` (for example, syncing prices from a staging table or applying an aggregated summary).

- **Target restriction**: `target` must statically resolve to a single imported base table `table` (of record type `R`), optionally filtered with `.filter(...)`, `.filter_join(...)`, or `.exclude_join(...)` and no other relational operations. Unlike `update`, an extra `.filter(...)` is not required because `pred` acts as the join filter (only matching rows of `target` are updated).
- **Arguments**: `source: rel S`, `pred: \(R, S) -> Bool3`, and `updater: \(R, S) -> R`. `updater` follows the same rules as `update` (§7.2) and must update the **target** row parameter `t` (`t { col: expr, ... }`), with both `t` and `s` in scope on the right-hand side.
- **Multi-match behavior**: If multiple rows of `source` match the same row of `target`, which source row's values take effect is unspecified (matching SQL `UPDATE ... FROM` / `UPDATE ... JOIN`).
- **Lowering & `returning`**: Lowers to `UPDATE table SET ... FROM (source) AS _r WHERE ...` on PostgreSQL and SQLite (3.33+), and `UPDATE table INNER JOIN (source) AS _r ON (...) SET table.col = ... [WHERE ...]` on MySQL and MariaDB. Chaining `.returning(\r -> ...)` is supported on dialects with `Capabilities::returning` and exposes the updated target table row `R`.
- **Type**: `mod int` (evaluates to the driver's native affected-row count: matched rows on PostgreSQL and SQLite, and changed rows on MySQL/MariaDB unless `CLIENT_FOUND_ROWS` is enabled on the caller's connection, so an `UPDATE` whose matched row already has the new values returns `0` on MySQL/MariaDB).

### 7.3 `delete`

```text
target.delete()
```

- **Target restriction**: Identical to `update` — `target` must statically resolve to a single imported base table `table` with **at least one** `.filter(...)`, `.filter_join(...)`, or `.exclude_join(...)` applied and no other relational operations. Calling `.delete()` on an unfiltered base table is a compile-time error; write `table.filter(\_ -> true).delete()` explicitly when deleting every row is intended. Multiple chained predicates are combined with `&&`.
- **Type**: `mod int` (evaluates to the number of deleted rows).

### 7.4 `on_conflict` (upsert)

```text
insert_expr.on_conflict(:col1, :col2, ...)
insert_expr.on_conflict(:col1, :col2, ..., updater)
insert_expr.on_conflict()
insert_expr.on_conflict(updater)
```

- **Receiver**: `insert_expr` must statically resolve to a single `insert` modification expression of type `mod int` that does not already have `.on_conflict(...)` or `.returning(...)` attached.
- **Target columns (`:col1, :col2, ...`)**: Zero or more unique column names belonging to the target table `R` (matching the variadic `:field` syntax of `group_by` and `sort`).
- **Action**:
  - **Omitted `updater` (`DO NOTHING`)**: Conflicting rows are silently skipped.
  - **With `updater` (`DO UPDATE`)**: `updater` must have type `\(R, R) -> R`, where the first element is the existing conflicting row (`existing`) and the second is the proposed row (`excluded`, SQL `EXCLUDED` / MySQL `VALUES(...)`). The same `record_update` rules as `update` apply (must return `existing { ... }` without removals, renames, unknown columns, or generated columns; inline empty updater is a compile-time error). If a dynamically composed `updater` assigns zero columns at runtime, non-conflicting rows are still inserted and conflicts become `DO NOTHING`.
- **Dialect support**:
  - **PostgreSQL & SQLite**: Lower to `ON CONFLICT [(cols)] DO NOTHING` / `ON CONFLICT (cols) DO UPDATE SET ...`. At least one `:col` target is required when `updater` is supplied.
  - **MySQL & MariaDB**: MySQL and MariaDB do not support column-targeted conflict clauses; target columns must be omitted (`on_conflict()` and dynamically empty updaters lower to `INSERT INTO t ... ON DUPLICATE KEY UPDATE col = t.col` using a non-generated column — **not** `INSERT IGNORE`, so foreign-key and other constraint violations still fail — and `on_conflict(updater)` lowers to `INSERT INTO t ... ON DUPLICATE KEY UPDATE ...` using `VALUES(col)` for `excluded`). Supplying `:col` targets on MySQL/MariaDB is rejected. The returned `int` preserves MySQL/MariaDB's native `affected_rows` semantics (`1` for an inserted row, `2` for an updated row, and `0` for an unchanged or skipped duplicate when `CLIENT_FOUND_ROWS` is off).
- **Type**: `mod int` (may be followed by `.returning(proj)` to yield `mod rel S`).

### 7.5 `returning`

```text
mod_expr.returning(proj)
mod_expr.returning(proj).first()
mod_expr.returning(proj).one()
```

- **Receiver**: `mod_expr` must be a modification expression of type `mod int` whose target base table (with row type `R`) is statically known and unique (i.e. an `insert`, `insert(...).on_conflict(...)`, `update`, `update_from_join`, or `delete` expression, not `mod::noop`, not a modification that already has `.returning(...)` attached, and not a merged `if`/`match` targeting two different tables or `mod::noop`; when branching, attach `.returning(...)` inside each real branch).
- **Projection (`proj`)**: Must have type `\R -> S` and produce an **explicit** record projection `S` (no `RETURNING *`; see §2.4).
- **Semantics**: Evaluates `proj` against each inserted/upserted row (for `insert` / `on_conflict`), post-update target row (for `update` / `update_from_join`), or pre-delete row (for `delete`), including any database-computed `DEFAULT` or `GENERATED` values, and returns the resulting multiset of records. Lowers to SQL `RETURNING ...`. Requires `Capabilities::returning` (unsupported on MySQL/MariaDB, where `returning = false`).
- **Single-row cardinality (`.first()` / `.one()`)**:
  - `m.first()` converts `mod rel S` to `mod First<S>` (0 or 1 row; materializes to `Maybe<S>` / an optional row).
  - `m.one()` converts `mod rel S` to `mod One<S>` (exactly 1 row; materializes to `S`, raising a runtime error if 0 or more than 1 rows are returned — including when a dynamically empty `update` or empty bulk `insert` executes no SQL).
  - Cardinality is enforced on the returned rows rather than in SQL: **no** SQL `LIMIT` is injected into `RETURNING`, so the full DML statement runs to completion and all returned rows are drained before truncating to at most 1 row (`.first()`) or checking `len == 1` (`.one()`).
  - Calling `.first()` or `.one()` on `mod int` (without `.returning(...)`), or chaining relational operations or `.first()`, `.one()`, `.returning(...)`, `.on_conflict(...)`, `.lock_for_update(...)`, or `.lock_for_share(...)` after `mod First<S>` or `mod One<S>`, is a compile-time error.
- **Type**: `mod rel S` (or `mod First<S>` after `.first()`, `mod One<S>` after `.one()`).
- **Order**: Unordered (matching SQL `RETURNING`).

### 7.6 `mod::noop`

```text
mod::noop
```

`mod::noop` is a polymorphic no-op modification value (reusing the reserved `mod` keyword, with no parentheses or braces). It executes **no SQL** at runtime and touches no tables or columns in the module's `referenced_schema` footprint.

- **Polymorphic types & runtime results** (inferred from context such as a `modify` return type, `let` annotation, type ascription, or sibling `if`/`match` branch):
  - `mod int` — returns `0`.
  - `mod rel S` — returns `[]`.
  - `mod First<S>` — returns `unknown`.
- **Branching**: Valid in `if`/`else` and `match` branches alongside real modifications of the same `mod` type (for example, returning `mod::noop` when an optional write is skipped).
- **Compile-time rejections**:
  - Coercing or instantiating `mod::noop` as `mod One<S>` (a no-op always yields 0 rows).
  - Calling `.returning(...)` or `.on_conflict(...)` directly on `mod::noop`, calling `.first()`/`.one()` on an unconstrained `mod::noop`, or calling `mod::noop(...)` as a function.
  - Leaving its target `mod` type unconstrained/ambiguous, or instantiating it with a generic type parameter or any type other than `mod int`, `mod rel S`, or `mod First<S>`.

---

## 8. Declarative Test Suites (`suite`)

`suite` blocks define real-database unit tests executed by `rpcql test` / `rpcqlc test`. They are omitted from production `CompiledModule` artifacts and do not affect `content_hash`.

- **Discovery**: `rpcql test` compiles the project entry file along with all sibling and nested `.rpcql` files in the entry directory (such as `*_test.rpcql`).
- **Fixtures (`db`)**:
  - `db base { table { { col: expr, ... }, ... } }` declares seed rows (omitted nullable or `DEFAULT` columns receive `NULL`/default; bare identifier shorthand `{ col }` for `{ col: col }` is allowed in both `db` and `seed` rows).
  - `db child from base { ... }` extends a parent fixture (appending additional rows).
  - `import other_mod::other_suite::base [as alias];` imports a fixture from another suite (only allowed inside a `suite`).
  - Inside a `test` body, `seed table { { col: expr, ... }, ... };` inserts additional rows into that test's isolated copy.
- **Isolation**: Every test runs against a real database (in-memory SQLite initialized from DDL, or a temporary isolated database on PostgreSQL/MySQL/MariaDB) wrapped in a transaction/savepoint so mutations never leak between tests or cases.
- **Parameterized tests**: `test name(p1: T1, p2: T2) using base { ... } params { "case label": (v1, v2), ... }`. Labels are required. Single-parameter tests omit the 1-tuple wrapper (`"case label": v1`).
- **Immediate execution & materialization**: Calling a `query` or `modify` entry point inside a `test` executes it immediately against the active test database and returns a fully materialized value:
  - `rel R` → `List<R>`, `First<R>` → `Maybe<R>`, `One<R>` → `R`, `mod int` → `int`, `mod rel R` → `List<R>`, `mod First<R>` → `Maybe<R>`, `mod One<R>` → `R`.
  - Materialization applies recursively through tuples, lists, `Maybe`, and nominal `struct` / `enum` return types: accessing fields (e.g. `overview.makes`, `overview.featured_pick`), destructuring, `match`ing, and constructing struct/enum literals against an expected materialized type (such as `assert_eq(overview, CatalogOverview { ... })` or `overview == CatalogOverview { ... }`) all see the materialized field types. The compiler tracks materialized nominal types internally so a materialized `struct`/`enum` cannot be passed back to a helper `fn` expecting raw `rel` fields; plain structs/enums containing no `rel`/`First`/`One`/`mod` fields remain unmaterialized and freely interchangeable with ordinary values.
- **Assertions** (all accept an optional trailing string message):
  - `assert(cond [, msg])`
  - `assert_eq(actual, expected [, msg])`
  - `assert_ne(actual, expected [, msg])`
  - `assert_bag_eq(actual_list, expected_list [, msg])` (order-insensitive multiset equality)
  - `assert_err(expr)` (passes iff evaluating `expr` raises a runtime or database error)

---

## 9. Host Database Engine Contract

Built-in dialects are `sqlite`, `postgres`, `mysql` (MySQL 8+), and `mariadb` (MariaDB 10.6+); external backends may be configured via the JSONL subprocess protocol (see [BACKEND_PROTOCOL.md](./BACKEND_PROTOCOL.md)). An embedding supplies the following to the rpcql compiler and runtime:

1. **Scalar types**: Names (lowercase), literal compatibility, equality/ordering support, arithmetic/numeric signatures (including mappings for required `bool` and `int`, and the result type of `avg`), and `can_cast` / `eval_cast` for `cast(expr, T)`.
2. **Capabilities**: Feature flags checked at compile time and in `rpcql-lsp` (all default to `true` when omitted):
   - `returning` — `.returning(...)` on modifications (`false` on `mysql`/`mariadb`).
   - `full_outer_join` — `.outer_join(...)` (`false` on `mysql`/`mariadb`).
   - `targeted_on_conflict` — explicit conflict columns in `.on_conflict(:col, ...)` (`false` on `mysql`/`mariadb`).
   - `framed_ranking_windows` — explicit `rows`/`range` frames on ranking/navigation window functions (`false` on `mysql`/`mariadb`).
   - `row_locking` — `.lock_for_update` / `.lock_for_share` (`false` on `sqlite`).
   - `row_lock_share_modifiers` — `nowait` / `skip_locked` on `.lock_for_share` (`false` on `mariadb`).
   - `row_lock_outer_join` — row locking on `left_join` / `right_join` / `outer_join` (`false` on `postgres` and `sqlite`, `true` on `mysql`/`mariadb`).
3. **Table catalog**: Mapping from table names to record types `R` (with nullable columns represented as `Maybe<T>`), plus per-column metadata indicating whether each column has a `DEFAULT`, whether it is `GENERATED ALWAYS`, and any dialect custom type names (e.g. PostgreSQL `ENUM`s).
4. **Scalar functions**: Signatures of host-provided functions callable inside `qexpr` (e.g. `lower`, `like`, `abs`, `now`).
5. **Aggregate functions**: Implementations of the standard aggregates in §6.5, plus any engine-specific aggregates.
6. **Query compilation & parameterization**: Every cross-stage captured value must be bound as a parameterized query value (or equivalent injection-safe encoding), never spliced into raw SQL text. Backends should prune unreferenced columns from base table scans so dropping an unread column does not break existing queries.
7. **Runtime schema compatibility verification**: The compiler records each module's **referenced schema footprint** (only the tables and columns reachable from its `query` and `modify` entry points — read in filters/joins/projections/updaters/returning, or written in `insert`/`update`/`update_from_join`; a `count()`-only query or `DEFAULT VALUES` insert records the table with zero columns) alongside the full compile-time catalog. When a compiled module is first loaded against a live database (keyed by module `content_hash`), the runtime verifies the live catalog against the referenced footprint:
   - **Allowed**: extra tables, extra columns on existing tables, and safe nullability narrowing (`Maybe<T>` → `T`, e.g. `SET NOT NULL`). *(Note: adding a new required `NOT NULL` column without a `DEFAULT` to a table targeted by an older `insert` cannot be satisfied by the old `insert` and will fail at execution time or during runtime check.)*
   - **Rejected**: missing referenced tables, missing referenced columns, incompatible base column types, and unsafe nullability widening (`T` → `Maybe<T>`, e.g. `DROP NOT NULL`).

---

## 10. Deferred / Future Extensions

The following are intentionally out of scope for v1, and v1 is designed not to preclude adding them later:

- **Row polymorphism** (e.g. `fn only_active<r>(q: rel {active: bool, ..r}) -> rel {active: bool, ..r}`) for field-level generic helpers.
- **General subqueries in `qexpr`** (scalar subqueries, `OR EXISTS (...)`, `OR col IN (SELECT ...)`). Correlated `AND EXISTS` / `AND NOT EXISTS` and joined updates are already covered by `filter_join`, `exclude_join`, and `update_from_join`.
- **Recursive queries** (`WITH RECURSIVE`).
- **Nested record / tuple / relation fields** inside record types.
- **First-class field accessors** (`Field<R, T>`).
- **Additional data modification forms**: multi-statement transactional `modify` blocks.
- **Explicit table aliases** in imports (e.g. `import schema::users as u;`) and multi-schema namespaces.

---

## 11. Worked Example

```rust
import schema::users;
import schema::orders;

struct OrderSummaryFilter {
    min_total: Maybe<int>,
    only_active_users: bool,
    limit: Maybe<int>,
    offset: int,
}

type OrderSummary = {
    user_id: int,
    name: string,
    order_count: int,
    total_spent: Maybe<int>,
};

fn paginate<R>(q: rel R, limit: Maybe<int>, offset: int) -> rel R {
    var out = q.offset(offset);
    if let n = limit {
        out = out.limit(n);
    }
    out
}

query summarize_orders(opts: OrderSummaryFilter) -> rel OrderSummary {
    var u = users;
    if opts.only_active_users {
        u = u.filter(\row -> row.active);
    }

    var o = orders;
    if !is_unknown(opts.min_total) {
        o = o.filter(\row -> row.amount >= opts.min_total);
    }

    let joined = u.left_join(
        o,
        \(user, order) -> user.id == order.user_id,
        \(user, order) -> {
            user_id: user.id,
            name: user.name,
            amount: order.amount,
        },
    );

    let grouped = joined.group_by(
        :user_id,
        :name,
        \row -> {
            user_id: row.user_id,
            name: row.name,
            order_count: count(row.amount),
            total_spent: sum(row.amount),
        },
    );

    paginate(
        grouped.sort(:total_spent desc unknowns_last, :user_id asc),
        opts.limit,
        opts.offset,
    )
}
```
