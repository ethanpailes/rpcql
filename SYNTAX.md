# rpcql Syntax Specification (v1)

This document defines the lexical and syntactic grammar of **rpcql** (v1). For type rules, staging behavior, and evaluation semantics, see [SEMANTICS.md](./SEMANTICS.md). For the high-level vision, see [README.md](./README.md).

## 1. Notation

Grammar rules use Extended Backus-Naur Form (EBNF):

| Form | Meaning |
| --- | --- |
| `"text"` | Terminal literal token |
| `UPPER_CASE` | Lexical token |
| `lower_case` | Non-terminal rule |
| `a b` | Sequence (`a` followed by `b`) |
| `a \| b` | Alternation (`a` or `b`) |
| `a?` | Optional (zero or one) |
| `a*` | Zero or more |
| `a+` | One or more |
| `( ... )` | Grouping |
| `a - b` | Set difference (`a` excluding `b`) |

Trailing commas are permitted in all comma-separated lists enclosed by `(...)`, `[...]`, or `{...}`.

---

## 2. Lexical Structure

Source files are encoded as UTF-8.

### 2.1 Whitespace and Comments

Whitespace (` `, `\t`, `\r`, `\n`) separates tokens and is otherwise insignificant.

- **Line comments** begin with `//` (excluding `///` unless starting with `////`) and run to the next `\n` or end of file.
- **Doc comments** (`DOC_COMMENT`) begin with `///` (not followed by `/`) and run to the next `\n` or end of file. Consecutive `///` lines attach as a single doc string (stripping at most one leading space per line, joined by `\n`) to the immediately following `type`, `struct`, `enum`, `fn`, `query`, `modify`, `suite`, `struct_field`, or `enum_variant`. A `///` comment anywhere else is a compile-time error.
- **Block comments** begin with `/*` and end at the first `*/` (non-nested).

### 2.2 Identifiers

```ebnf
IDENT       = ( IDENT_START IDENT_CONT* - KEYWORD )
            | "r#" ( IDENT_START IDENT_CONT* - "_" ) ;
IDENT_START = "a".."z" | "A".."Z" | "_" ;
IDENT_CONT  = IDENT_START | "0".."9" ;
```

**Raw identifiers (`r#ident`)**:
- Rust-style `r#ident` is accepted uniformly in any `IDENT` position (for example, `:r#ident` field selectors, `e.r#type`, `{ r#type: "x" }`, `{ r#type }`, `schema::r#type`, `import schema::r#type;`, `let r#type = ...`, `struct S { r#type: text }`, `db d { r#type { ... } }`, and `seed r#type { ... };`).
- The lexer strips the `r#` prefix into the stored identifier string (so `r#type` matches a database column named `"type"` directly, and `r#foo` is the same identifier as `foo`).
- Empty `r#` (at end of input), `r#` followed by a non-`IDENT_START` character (e.g. `r#123`, `r# foo`), and `r#_` (so it does not alias the `_` wildcard) are lexer errors.
- The pretty-printer re-emits the `r#` prefix whenever an identifier matches a reserved keyword.

**Conventions** (not enforced by the lexer unless noted in [SEMANTICS.md](./SEMANTICS.md)):
- `snake_case` for variables, functions, queries, fields, and tables.
- `lowercase` for built-in and pluggable host-engine scalar types (e.g. `bool`, `int`, `string`, `float64`, `timestamp`).
- `PascalCase` for `struct`/`enum` names, `type` aliases, generic type parameters, and built-in parameterized types (`Maybe`, `List`, `First`, `One`).

### 2.3 Keywords

**Reserved keywords** (cannot be used as a bare `IDENT`; use `r#<keyword>` for a raw identifier):

```text
break    continue  else      enum      false     fn
for      if        import    in        let       match
mod      modify    query     rel       return    schema
struct   suite     true      type      typeof    unknown
var      while
```

**Contextual keywords** (valid as `IDENT` elsewhere; carry special meaning only in the listed positions):

| Position | Contextual keywords |
| --- | --- |
| `import_decl` / `suite` `db` import | `as` |
| `sort_key` | `asc`, `desc`, `unknowns_first`, `unknowns_last` |
| `window(...)` clauses | `partition`, `sort`, `rows`, `range` |
| `lock_for_update` / `lock_for_share` | `nowait`, `skip_locked` |
| `type_expr` (immediately followed by `(`) | `rowof` |
| `mod::noop` expression (immediately after `mod::`) | `noop` |
| `suite` blocks & `test` bodies | `db`, `from`, `test`, `using`, `params`, `seed` |

### 2.4 Literals

```ebnf
INT_LIT    = DIGIT ( DIGIT | "_" )* ;
FLOAT_LIT  = DIGIT ( DIGIT | "_" )* "." DIGIT ( DIGIT | "_" )* EXPONENT?
           | DIGIT ( DIGIT | "_" )* EXPONENT ;
EXPONENT   = ( "e" | "E" ) ( "+" | "-" )? DIGIT ( DIGIT | "_" )* ;
DIGIT      = "0".."9" ;

STRING_LIT = '"' ( STRING_CHAR | ESCAPE )* '"' ;
STRING_CHAR = /* any Unicode scalar except '"', '\', and '\n' */ ;
ESCAPE     = "\" ( '"' | "\" | "n" | "r" | "t" | "0" | "u{" HEX+ "}" ) ;
HEX        = "0".."9" | "a".."f" | "A".."F" ;

BOOL_LIT   = "true" | "false" ;
```

The `unknown` literal represents an absent/unknown value of type `Maybe<T>`.

The unit literal is written `()`.

### 2.5 Field Selectors

Field selectors name a record field in dedicated relational- and modification-operation positions (`group_by`, `sort`, `window` `partition`/`sort`, and `on_conflict`). They are **syntax-only** and cannot appear as general script or query expressions.

```ebnf
field_selector = ":" IDENT ;
```

No whitespace is permitted between `:` and `IDENT` (including raw identifiers such as `:r#type`, with no whitespace between `:`, `r#`, and the identifier text).

### 2.6 Punctuation and Operators

```text
(  )  {  }  [  ]  ,  ;  :  ::  .  ..  ..=  @  \  |  ->  =>  =
+  -  *  /  %  !  &  &&  ||  ??
==  !=  <  <=  >  >=
```

---

## 3. Program Structure

An rpcql file (module) consists of zero or more top-level items.

```ebnf
program        = item* EOF ;

item           = import_decl
               | DOC_COMMENT* type_alias_decl
               | DOC_COMMENT* struct_decl
               | DOC_COMMENT* enum_decl
               | DOC_COMMENT* fn_decl
               | DOC_COMMENT* query_decl
               | DOC_COMMENT* modify_decl
               | DOC_COMMENT* suite_decl ;
```

### 3.1 Imports

`import` declarations bring either database tables from the host catalog (`schema`) or other `.rpcql` modules/symbols into scope.

```ebnf
import_decl    = "import" "schema" "::" IDENT ";"
               | "import" type_path ( "as" IDENT )? ";" ;
```

(`as` is a contextual keyword recognized only inside `import_decl`.)

- **Table imports** (`import schema::users;`) may appear at the top level or inside any block. Tables may also be referenced directly inline as `schema::users` without an import. Wildcard imports (`*`) are not supported.
- **Module and symbol imports** (`import inventory;`, `import common::pagination as page;`, `import common::Patch;`, `import common::Patch as P;`) may appear **only at the top level** and do **not** allow wildcard `*` imports.

Examples:

```rust
import schema::users;
import inventory;
import common::pagination as page;
import common::Patch;
```

### 3.2 Type Aliases, Structs, and Enums

```ebnf
type_alias_decl = "type" IDENT type_params? "=" type_expr ";" ;

struct_decl     = "struct" IDENT type_params? "{" ( struct_field ( "," struct_field )* ","? )? "}" ;
struct_field    = DOC_COMMENT* IDENT ":" type_expr ;

enum_decl       = "enum" IDENT type_params? "{" ( enum_variant ( "," enum_variant )* ","? )? "}" ;
enum_variant    = DOC_COMMENT* IDENT                                                        /* unit variant */
                | DOC_COMMENT* IDENT "(" ( type_expr ( "," type_expr )* ","? )? ")"         /* tuple variant */
                | DOC_COMMENT* IDENT "{" ( struct_field ( "," struct_field )* ","? )? "}" ; /* struct variant */

type_params     = "<" IDENT ( "," IDENT )* ","? ">" ;
```

`struct` and `enum` declare **nominal** scripting types (used for RPC parameters and helper state). `enum` is a Rust-style tagged union supporting unit, tuple, and struct variants; variants are always referenced qualified with `::` (e.g. `SortBy::Name`, `DateFilter::After(ts)`). Structural record types are written with `{ ... }` in `type_expr` and may be named with `type`.

### 3.3 Functions, Queries, and Modifications

```ebnf
fn_decl        = "fn" IDENT type_params? "(" param_list? ")" ( "->" type_expr )? block ;
query_decl     = "query" IDENT type_params? "(" param_list? ")" ( "->" type_expr )? block ;
modify_decl    = "modify" IDENT type_params? "(" param_list? ")" ( "->" type_expr )? block ;

param_list     = param ( "," param )* ","? ;
param          = pattern ":" type_expr ;
```

- `fn` defines a script helper function. If `-> type_expr` is omitted, the return type is inferred from the body (a block with no trailing expression and no value-bearing `return` infers `()`).
- `query` defines an RPC query entry point. Its `-> type_expr` annotation is optional; when omitted, the return type is inferred from the body. It may resolve to `rel R`, `First<R>`, `One<R>`, or any RPC-serializable script value containing zero or more staged relation/row values (see [SEMANTICS.md](./SEMANTICS.md) §2.4).
- `modify` defines a write RPC entry point (`insert`, `update`, `update_from_join`, `delete`, or `mod::noop`). Its `-> type_expr` annotation is optional; when omitted, the return type is inferred from the body. In either case, it must resolve to a modification type `mod int` (affected-row count), `mod rel R` (when `.returning(...)` is attached), `mod First<R>` (`.returning(...).first()`), or `mod One<R>` (`.returning(...).one()`).
- Functions always conceptually take a **single parameter**:
  - `fn f() -> T` desugars to a single parameter of type `()`.
  - `fn f(a: A, b: B) -> T` desugars to a single tuple parameter `(a, b): (A, B)`.
  - `fn f(a: A) -> T` takes a single parameter of type `A`.

### 3.4 Test Suites (`suite`)

```ebnf
suite_decl     = "suite" IDENT "{" suite_item* "}" ;

suite_item     = "import" type_path ( "as" IDENT )? ";"
               | db_decl
               | test_decl ;

db_decl        = "db" IDENT ( "from" type_path )? "{" seed_table* "}" ;
seed_table     = IDENT "{" ( seed_row ( "," seed_row )* ","? )? "}" ;
seed_row       = "{" ( IDENT ( ":" expr )? ( "," IDENT ( ":" expr )? )* ","? )? "}" ;

test_decl      = "test" IDENT "(" param_list? ")" ( "using" type_path )? block
                 ( "params" "{" ( test_case ( "," test_case )* ","? )? "}" )? ;
test_case      = STRING_LIT ":" expr ;
```

`suite` blocks are compiled only when running `rpcql test` / `rpcqlc test` (they are omitted from production `CompiledModule` output). Inside a `suite`, `import` resolves a named `db` fixture (`<mod...>::<suite>::<db>`), `db` declares a seed fixture (optionally extending another via `from`), and `test` declares an isolated test case (optionally parameterized via `params { "case label": expr, ... }`).

---

## 4. Type Syntax

```ebnf
type_expr          = fn_type
                   | callback_type
                   | rel_type
                   | mod_type
                   | ptr_type
                   | postfix_type ;

fn_type            = "fn" "(" type_list? ")" "->" type_expr ;
callback_type      = "\" type_expr "->" type_expr ;
rel_type           = "rel" postfix_type ;
mod_type           = "mod" ( rel_type | postfix_type ) ;
ptr_type           = "*" type_expr ;

postfix_type       = primary_type record_type_update* ;

primary_type       = named_type
                   | typeof_type
                   | rowof_type
                   | record_type
                   | tuple_or_paren_type ;

typeof_type        = "typeof" "(" expr ")" ;
rowof_type         = "rowof" "(" expr ")" ;

named_type         = type_path type_args? ;
type_args          = "<" type_expr ( "," type_expr )* ","? ">" ;

record_type        = "{" ( record_type_field ( "," record_type_field )* ","? )? "}" ;
record_type_field  = IDENT ":" type_expr ;

record_type_update = "{" ( record_type_clause ( "," record_type_clause )* ","? )? "}" ;
record_type_clause = IDENT ":" type_expr       /* add or overwrite field type */
                   | "-" IDENT                 /* remove field */
                   | IDENT "=>" IDENT ;        /* rename field */

tuple_or_paren_type = "(" ")"                                             /* unit */
                    | "(" type_expr "," ")"                               /* 1-tuple */
                    | "(" type_expr ( "," type_expr )+ ","? ")"           /* n-tuple */
                    | "(" type_expr ")" ;                                 /* grouping */

type_list          = type_expr ( "," type_expr )* ","? ;
```

**Notes**:
- `rel` binds looser than record type updates, so `rel User {-deleted_at}` parses as `rel (User {-deleted_at})`.
- `mod` wraps either a `rel_type` (e.g. `mod rel { id: int }`) or a `postfix_type` (specifically `mod int`, `mod First<R>`, or `mod One<R>`).
- `rowof` is a contextual keyword in `type_expr` position only when immediately followed by `(`; variables, columns, and types named `rowof` remain valid without `r#`. Like `typeof`, `rowof(expr)` is a `primary_type`, so `rel rowof(users) { -password_hash }` parses as `rel (rowof(users) { -password_hash })`.
- `fn(A, B) -> C` desugars to `fn((A, B)) -> C`; `fn() -> C` desugars to `fn(()) -> C`.
- Multi-parameter relation callbacks use a tuple type: `\(R1, R2) -> bool`.
- `->` is right-associative: `fn(A) -> fn(B) -> C` parses as `fn(A) -> (fn(B) -> C)`.
- `Maybe<T>`, `List<T>`, `First<R>`, and `One<R>` use standard `named_type` syntax.

---

## 5. Patterns

**Irrefutable patterns** (`pattern`) are used in `let` (without `else`), `var`, `for`, `fn`/`query`/`modify` parameters, and `\` callbacks (struct destructuring applies only to script `struct`s, not records inside `\r -> ...`).

```ebnf
pattern        = "_"
               | IDENT
               | "(" ")"
               | "(" pattern "," ")"
               | "(" pattern ( "," pattern )+ ","? ")"
               | "(" pattern ")"
               | IDENT "{" struct_pattern_fields? "}" ;

struct_pattern_fields
               = struct_pattern_field ( "," struct_pattern_field )* ( "," ".." )? ","?
               | ".." ;
struct_pattern_field
               = IDENT ( ":" pattern )? ;
```

**Match patterns** (`match_pattern`) may be refutable and are used in `match` arms, `if let`, and `let ... else` (script phase only).

```ebnf
match_pattern  = single_pattern ( "|" single_pattern )* ;

single_pattern = "_"
               | pat_literal
               | type_path "(" ( match_pattern ( "," match_pattern )* ","? )? ")"   /* enum tuple variant */
               | type_path "{" match_struct_fields? "}"                             /* struct or enum struct variant */
               | type_path                                                          /* binding IDENT or Enum::Variant */
               | "(" ")"
               | "(" match_pattern "," ")"
               | "(" match_pattern ( "," match_pattern )+ ","? ")"
               | "(" match_pattern ")" ;

pat_literal    = "-"? INT_LIT | "-"? FLOAT_LIT | STRING_LIT | BOOL_LIT | "unknown" ;

match_struct_fields
               = match_struct_field ( "," match_struct_field )* ( "," ".." )? ","?
               | ".." ;
match_struct_field
               = IDENT ( ":" match_pattern )? ;

type_path      = IDENT ( "::" IDENT )* ;
```

---

## 6. Statements and Blocks

```ebnf
block          = "{" stmt* expr? "}" ;

stmt           = ";"
               | import_decl
               | seed_stmt
               | let_stmt
               | var_stmt
               | assign_stmt
               | return_stmt
               | break_stmt
               | continue_stmt
               | block_expr_stmt
               | expr_stmt ;

let_stmt       = "let" pattern ( ":" type_expr )? "=" expr ";"
               | "let" match_pattern ( ":" type_expr )? "=" expr "else" block ";" ;
var_stmt       = "var" pattern ( ":" type_expr )? "=" expr ";" ;

assign_stmt    = lvalue "=" expr ";" ;
lvalue         = IDENT
               | "*" lvalue
               | lvalue "." IDENT
               | "(" lvalue ")" ;

return_stmt    = "return" expr? ";" ;
break_stmt     = "break" ";" ;
continue_stmt  = "continue" ";" ;

block_expr_stmt = if_expr | match_expr | while_expr | for_expr | block ;
expr_stmt      = expr ";" ;
seed_stmt      = "seed" seed_table ";" ;
```

- `let` introduces an immutable binding; `var` introduces a mutable binding.
- A trailing `expr` without a trailing `;` supplies the block's value (and acts as an implicit return when the block is a `fn`, `query`, or `modify` body). If omitted, the block evaluates to `()`.
- `block_expr_stmt` (`if`, `match`, `while`, `for`, or bare `{ ... }`) does not require a trailing `;` when used as a statement.

---

## 7. Expressions

rpcql has two syntactic/semantic expression contexts that share core operators and literals:

- **Script expressions** (`expr`): evaluated during the script phase. May contain control flow (`if`, `match`, `while`, `for`), blocks, script lambdas (`fn`), `struct` and `enum` literals, `List` literals, relation values, modification values (including `mod::noop`), and relation/modification operations (`rel.op(...)`, `mod.returning(...)`, `mod.returning(...).first()`, `mod.returning(...).one()`). May **not** contain standalone record literals or record updates (except as the direct argument to `.insert({ ... })`, or record literals inside `suite` `db`/`seed` rows and `test` bodies).
- **Query expressions** (`qexpr`): appear inside relation callbacks (`\r -> ...`) and compile into the database query expression. May contain literals, operators, field access, conditional `if`/`else`, host-engine function calls, record literals, and record updates. May **not** contain blocks with statements, `match`, loops (`while`, `for`), `let`/`var`, script lambdas, or `struct`/`enum` literals.

### 7.1 Operator Precedence and Associativity

Listed from **lowest** to **highest** precedence:

| Precedence | Operators | Associativity | Description |
| --- | --- | --- | --- |
| 1 | `\p -> e`, `fn(...) -> e` | Right | Callback / script lambda |
| 2 | `\|\|` | Left | Logical OR (Kleene 3VL) |
| 3 | `&&` | Left | Logical AND (Kleene 3VL) |
| 4 | `==`, `!=`, `<`, `<=`, `>`, `>=`, `in` | Non-associative | Comparison, list membership |
| 5 | `??` | Right\* | Unknown-coalescing |
| 6 | `+`, `-` | Left | Addition, subtraction |
| 7 | `*`, `/`, `%` | Left | Multiplication, division, remainder |
| 8 | `!`, `-`, `&`, `*` | Right (prefix) | Logical NOT, unary negation, address-of, dereference |
| 9 | `e(args)`, `e.f`, `e.0`, `e.op(...)`, `e { ... }` | Left (postfix) | Call, field/tuple access, relation/modification op, record update |

Comparison operators are non-associative, so `a < b < c` is a syntax error; write `a < b && b < c`.

\*`??` is right-associative (`a ?? b ?? c` parses as `a ?? (b ?? c)`) and binds looser than `+`, `-`, `*`, `/`, `%`, unary, and postfix operators, so `a + b ?? 0` parses as `(a + b) ?? 0`. Mixing `??` unparenthesized with `||`, `&&`, or any comparison/membership operator (`==`, `!=`, `<`, `<=`, `>`, `>=`, `in`) is a **parse error** in both script `expr` and query `qexpr`; parentheses are required (e.g. `(a ?? b) == c`, `a == (b ?? c)`, `(a ?? b) && c`, `(a in xs) ?? false`).

### 7.2 Header-Expression Restriction (`expr_no_brace`)

In `if`, `match`, `while`, and `for` headers, unparenthesized trailing `{ ... }` expressions (struct/enum-variant literals `Foo { ... }` / `E::V { ... }` and record updates `r { ... }`) are disallowed so that `{` unambiguously opens the branch, match, or loop body. Wrap the expression in parentheses if needed, e.g. `if (Foo { a: 1 }) == x { ... }`.

The grammar marks these positions with `expr_no_brace` (and `qexpr_no_brace` in query `if` conditions). They are identical to `expr` / `qexpr` except `struct_lit` and `record_update` are excluded unless enclosed in `(...)` or `[...]`.

### 7.3 Script Expressions

```ebnf
expr           = if_expr
               | match_expr
               | while_expr
               | for_expr
               | script_record_lit             /* `suite` `test` blocks only; `{ id }` is a block */
               | block
               | script_lambda
               | query_callback
               | or_expr ;

if_expr        = "if" "let" match_pattern "=" expr_no_brace block else_clause?
               | "if" expr_no_brace block else_clause? ;
else_clause    = "else" ( if_expr | block ) ;

match_expr      = "match" expr_no_brace "{" match_arm_list? "}" ;
match_arm_list  = ( block_match_arm ","? | expr_match_arm "," )* ( block_match_arm ","? | expr_match_arm ","? ) ;
block_match_arm = match_pattern match_guard? "=>" block_expr_stmt ;
expr_match_arm  = match_pattern match_guard? "=>" expr ;
match_guard     = "if" expr ;

while_expr     = "while" expr_no_brace block ;
for_expr       = "for" pattern "in" expr_no_brace block ;

script_lambda  = "fn" "(" lambda_param_list? ")" "->" expr
               | "fn" "(" lambda_param_list? ")" ( "->" type_expr )? block ;
lambda_param_list = lambda_param ( "," lambda_param )* ","? ;
lambda_param   = pattern ( ":" type_expr )? ;

or_expr        = and_expr ( "||" and_expr )* ;
and_expr       = cmp_expr ( "&&" cmp_expr )* ;
cmp_expr       = coalesce_expr ( cmp_op coalesce_expr )? ;
cmp_op         = "==" | "!=" | "<" | "<=" | ">" | ">=" | "in" ;
coalesce_expr  = add_expr ( "??" coalesce_expr )? ; /* cannot mix unparenthesized with ||, &&, or cmp_op */
add_expr       = mul_expr ( ( "+" | "-" ) mul_expr )* ;
mul_expr       = unary_expr ( ( "*" | "/" | "%" ) unary_expr )* ;
unary_expr     = ( "!" | "-" | "&" | "*" ) unary_expr
               | postfix_expr ;

postfix_expr   = primary_expr postfix_op* ;
postfix_op     = "(" arg_list? ")"             /* function call */
               | "." rel_op_call               /* relation or modification op (only on rel / mod) */
               | "." IDENT                     /* struct field access */
               | "." INT_LIT ;                 /* tuple element access */

primary_expr   = literal
               | mod_noop                      /* polymorphic no-op modification */
               | struct_lit                    /* excluded in expr_no_brace */
               | type_path                     /* variable IDENT or enum variant Enum::Variant */
               | list_lit
               | tuple_or_paren_expr ;

mod_noop       = "mod" "::" "noop" ;

struct_lit     = type_path "{" ( struct_lit_field ( "," struct_lit_field )* ","? )? "}" ;
struct_lit_field = IDENT ( ":" expr )? ;       /* shorthand `a` desugars to `a: a` */

script_record_lit
               = "{" IDENT ":" expr ( "," struct_lit_field )* ","? "}"
               | "{" IDENT "," ( struct_lit_field ( "," struct_lit_field )* ","? )? "}" ;

list_lit       = "[" ( expr ( "," expr )* ","? )? "]" ;

tuple_or_paren_expr = "(" ")"
                    | "(" expr ":" type_expr ")"                          /* type ascription */
                    | "(" expr "," ")"
                    | "(" expr ( "," expr )+ ","? ")"
                    | "(" expr ")" ;

arg_list       = expr ( "," expr )* ","? ;

literal        = INT_LIT | FLOAT_LIT | STRING_LIT | BOOL_LIT | "unknown" ;
```

**Notes**:
- For `script_lambda`, a single-expression body uses `->` (e.g. `fn(x) -> x + 1`). When both a return type and a single-expression body are desired, use a block: `fn(x: int) -> int { x + 1 }`. (More precisely: `fn(params) -> expr` and `fn(params) ( "->" type_expr )? block`.)
- Methods on non-relation/non-modification values do not exist in rpcql. Any `e.name(...)` is parsed as `rel_op_call` and requires `e` to have type `rel R` (or `First<R>` / `One<R>` for `lock_for_update` / `lock_for_share`, or `mod T` for `on_conflict`, `returning`, and — on `mod rel R` — `first` / `one`).

### 7.4 Relation and Modification Operations

```ebnf
rel_op_call    = "group_by" "(" field_selector ( "," field_selector )* "," query_callback ","? ")"
               | "aggregate" "(" query_callback ","? ")"
               | "window" "(" ( window_clause "," )* query_callback ","? ")"
               | "sort" "(" sort_key ( "," sort_key )* ","? ")"
               | "insert" "(" ( record_lit | expr ) ","? ")"
               | "on_conflict" "(" on_conflict_args? ")"
               | IDENT "(" arg_list? ")" ;

window_clause  = "partition" "(" field_selector ( "," field_selector )* ","? ")"
               | "sort" "(" sort_key ( "," sort_key )* ","? ")"
               | ( "rows" | "range" ) "(" window_bound? "..=" window_bound? ")" ;

window_bound   = "@" ( ( "-" | "+" ) INT_LIT )? ;

on_conflict_args
               = field_selector ( "," field_selector )* ( "," expr )? ","?
               | expr ","? ;

sort_key       = field_selector sort_dir? unknowns_pos? ;
sort_dir       = "asc" | "desc" ;
unknowns_pos   = "unknowns_first" | "unknowns_last" ;
```

Standard `IDENT "(" arg_list? ")"` relation operations in v1 are:
- `filter(pred)`
- `map(proj)`
- `inner_join(other, pred)` and `inner_join(other, pred, proj)`
- `left_join(other, pred)` and `left_join(other, pred, proj)`
- `right_join(other, pred)` and `right_join(other, pred, proj)`
- `outer_join(other, pred)` and `outer_join(other, pred, proj)`
- `cross_join(other)` and `cross_join(other, proj)`
- `filter_join(other, pred)` and `exclude_join(other, pred)`
- `limit(n)`
- `offset(n)`
- `first()` and `one()`
- `distinct()`
- `union(other)`
- `union_all(other)`
- `intersect(other)`
- `except(other)`
- `lock_for_update()` / `lock_for_update(nowait)` / `lock_for_update(skip_locked)` (terminal, `query` only; also valid on `First<R>` / `One<R>`)
- `lock_for_share()` / `lock_for_share(nowait)` / `lock_for_share(skip_locked)` (terminal, `query` only; also valid on `First<R>` / `One<R>`)

Standard `IDENT "(" arg_list? ")"` modification operations in v1 are (in addition to `insert` and `on_conflict` above):
- `update(updater)` (where `updater` is a query callback `\R -> R`)
- `update_from_join(source, pred, updater)` (where `pred: \(R, S) -> Bool3` and `updater: \(R, S) -> R`)
- `delete()`
- `returning(proj)` (where `proj` is a query callback `\R -> S`)
- `first()` and `one()` (on `mod rel S`, yielding `mod First<S>` and `mod One<S>`)

`group_by`, `aggregate`, and `window` require an inline `query_callback` literal (rather than an arbitrary callback expression) so that aggregate/window-context rules can be checked statically.

### 7.5 Query Callbacks and Query Expressions

```ebnf
query_callback = "\" pattern ( ":" type_expr )? "->" qexpr ;

qexpr           = q_if_expr
                | q_or_expr ;

q_if_expr       = "if" qexpr_no_brace "{" qexpr "}" "else" ( q_if_expr | "{" qexpr "}" ) ;

q_or_expr       = q_and_expr ( "||" q_and_expr )* ;
q_and_expr      = q_cmp_expr ( "&&" q_cmp_expr )* ;
q_cmp_expr      = q_coalesce_expr ( q_cmp_op q_coalesce_expr | "in" q_in_rhs )? ;
q_cmp_op        = "==" | "!=" | "<" | "<=" | ">" | ">=" ;
q_in_rhs        = "[" ( qexpr ( "," qexpr )* ","? )? "]"
                | "*"* IDENT ( "." IDENT | "." INT_LIT )* ;
q_coalesce_expr = q_add_expr ( "??" q_coalesce_expr )? ; /* cannot mix unparenthesized with ||, &&, q_cmp_op, or in */
q_add_expr     = q_mul_expr ( ( "+" | "-" ) q_mul_expr )* ;
q_mul_expr     = q_unary_expr ( ( "*" | "/" | "%" ) q_unary_expr )* ;
q_unary_expr   = ( "!" | "-" | "*" ) q_unary_expr
               | q_postfix_expr ;

q_postfix_expr = q_primary_expr q_postfix_op* ;
q_postfix_op   = "." IDENT                     /* record or captured-struct field access */
               | "." INT_LIT                   /* captured-tuple element access */
               | record_update ;               /* excluded in qexpr_no_brace */

q_primary_expr = literal
               | q_call
               | IDENT
               | record_lit
               | "(" qexpr ":" type_expr ")"           /* type ascription */
               | "(" qexpr ")" ;

q_call         = IDENT "(" ( qexpr ( "," qexpr )* ","? )? ")" ;
```

Mixing `??` unparenthesized with `||`, `&&`, `q_cmp_op`, or `in` — including a trailing `??` after `q_in_rhs` such as `x in xs ?? false` — is a parse error (see §7.1).

`q_call` invokes a built-in query-available scalar function (`is_unknown`, or `cast(expr, T)` where `T` is a dialect scalar type identifier), a built-in aggregate function (only valid in an aggregate or window context), a built-in window function (only valid inside `window(...)`), a host-engine scalar function, or a captured `\T -> U` query callback bound in an enclosing script scope (where `cb(a, b)` passes the tuple `(a, b)` and `cb()` passes `()`). User-defined script `fn` calls are not permitted inside `qexpr`.

### 7.6 Record Literals and Record Updates

```ebnf
record_lit     = "{" ( record_lit_item ( "," record_lit_item )* ","? )? "}" ;
record_lit_item = IDENT ":" qexpr              /* explicit field */
                | IDENT "." IDENT              /* shorthand projection: rec.field */
                | IDENT ;                      /* bare shorthand: id -> id: id */

record_update  = "{" ( record_update_clause ( "," record_update_clause )* ","? )? "}" ;
record_update_clause
               = IDENT ":" qexpr               /* add or overwrite field */
               | IDENT "." IDENT               /* shorthand add/overwrite from other.field */
               | "-" IDENT                     /* remove field */
               | IDENT "=>" IDENT ;            /* rename field */
```

Examples:

```rust
// Literal record
{foo: r.field1, bar: r.field2 + 1}

// Shorthand projection (produces {field1, field2})
{old_rec.field1, old_rec.field2}

// Bare identifier shorthand (produces {id: id, amount: amount} or {id: id, name: r.name})
{id, amount}
{id, r.name}

// Record update mixing add/overwrite, shorthand, remove, and rename
old_rec {
    new_field: r.x * 2,
    other.extra,
    -field_to_remove,
    old_name => new_name,
}
```

Bare identifier shorthand (`{ id, amount }` as sugar for `{ id: id, amount: amount }`) is supported in `record_lit` (including `insert({ id, amount })`, `map(\r -> { id, r.name })`, and `returning(\r -> { id })`), in `suite` `db` / `seed` rows, and in script-phase `script_record_lit` inside `suite` `test` blocks. In script `expr` position, a single-field record literal must be written `{ id, }` or `{ id: id }` because `{ id }` parses as a block; `{ id }` works directly in `qexpr`, `insert`, `db`, and `seed`.

---

## 8. Grammar Disambiguation Notes

1. **Braces `{}` and `{ id }` (block vs. record literal)**:
   - `{}` is always an empty block (evaluating to `()`) in `expr`, and always an empty record literal in `qexpr` (as well as `insert({})`, `db`, and `seed` rows).
   - In script `expr` position, `{ ... }` is parsed as a `script_record_lit` (valid only inside `suite` `test` blocks) only when it starts with `IDENT ":"` or `IDENT ","` (e.g. `{ id: 1 }`, `{ id, amount }`, `{ id, }`). A bare `{ id }` with no `:` or trailing `,` always parses as a block; write `{ id, }` or `{ id: id }` for a single-field record literal in script `expr` position. In `qexpr`, `insert({ ... })`, `db`, and `seed` rows, `{ id }` parses directly as a record literal.
2. **`struct_lit` vs. `block` and `record_update` vs. `block`**:
   Inside `if`, `match`, `while`, and `for` headers (`expr_no_brace` / `qexpr_no_brace`), `type_path { ... }` is never parsed as a struct/enum-variant literal or record update; `{` starts the body block. Parenthesize the literal or record update when needed.
3. **`-field` inside `record_update`**:
   A clause starting with `-` is always a field removal (never a unary negation expression), because standalone expressions cannot appear without a `field:` label in `record_update`.
4. **1-tuples vs. parenthesized expressions/types**:
   `(x)` is grouping; `(x,)` is a 1-tuple. `()` is the unit type/value.
5. **Generic calls vs. `<` comparison**:
   In v1, calls do not take explicit turbofish type arguments; generic function type parameters are inferred at call sites. `<` in expression position is therefore always the less-than operator. (Type arguments `<...>` appear only in `type_expr`.)
6. **Script lambda `->` disambiguation**:
   `script_lambda` has exactly two forms:
   ```ebnf
   script_lambda = "fn" "(" lambda_param_list? ")" "->" expr
                 | "fn" "(" lambda_param_list? ")" ( "->" type_expr )? block ;
   ```
   After `)`, if the next token is `{`, it is a block body with an inferred return type. If the next token is `->`, `-> type_expr { ... }` **always** parses as an explicit return type followed by a block body (never as a struct-literal expression body); otherwise `-> expr` parses a single-expression body with an inferred return type (note `-> { ... }` is parsed as a block expression with an inferred return type). To return a struct literal without writing an explicit return type, wrap it in braces or parentheses: `fn(v) -> { Pair { a: v } }` or `fn(v) -> (Pair { a: v })`.
7. **Float literal vs. tuple access**:
   `t.0.1` tokenizes as `IDENT(".") INT_LIT(".") INT_LIT`, not `IDENT(".") FLOAT_LIT`, whenever `.` immediately precedes a digit in `postfix_op`.
8. **Enum unit variants vs. bindings in `match_pattern`**:
   Because enum variants are always qualified as `Enum::Variant`, a bare `IDENT` in a pattern is unambiguously a variable binding (never a unit variant).
9. **`let ... else` initializer restriction**:
   To avoid `else` attaching to an `if` inside the initializer, the `expr` in `let pat = expr else block;` must not be an unparenthesized block-ending expression (`if`, `match`, `while`, `for`, or `block`); wrap it in parentheses if needed.
10. **Return-type `record_type_update` vs. body `block`**:
   Immediately before a `fn`, `query`, `modify`, or `script_lambda` body block, a trailing `{ ... }` on the return type (e.g. `fn f() -> rel User { -deleted_at } { ... }`) is parsed as a `record_type_update` only when its matching `}` is immediately followed by another `{`. Otherwise `{` begins the body block.
11. **`insert({ ... })` vs. block expression**:
   Inside `.insert(...)`, if the first token after `(` is `{`, it is always parsed as a `record_lit` (whose field values are `qexpr`s), never as a script block. To pass a `rel` value computed by a block, bind it to a variable or parenthesize the block: `t.insert(({ let q = ...; q }))`.
