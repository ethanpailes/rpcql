# rpcql

RPC Query Language.

rpcql is a query language for relational databases designed for applications
to use.

## Execution Model

rpcql's execution model differs a bit from the execution model for query languages
you might be used to. Most query languages immediately begin querying the database
based on the query they have been given. rpcql is a little different in that before
actually running the query engine against live tables, it first executes a "script"
metaprogramming phase that generates the query to be executed.

The entry point for an rpcql query is indicated with the `query` keyword. Aside from
this keyword, a query is just a regular rpcql script `fn` that must return a
value of type relation.

## The Script Phase

Before executing the relation expression query itself, rpcql runs a script phase.
Within the script phase, relation expressions are first class objects that can
be manipulated by rpcql script code. The goal of this phase is to replace the metaprogramming
that most web applications perform on SQL via string manipulation. This metaprogramming
is particularly prevalent on endpoints that filter over a flexible set of options.
Manipulating strings to generate queries can make for hard to follow application code,
and can lead to SQL injection vulnerabilities. By providing a script phase, rpcql
aims to simplify application code and make it easier to avoid security vulnerabilities.

Many queries don't require any metaprogramming at all, and queries like that don't
need to do any scripting in rpcql. They can instead just directly return a relation
expression to go straight to query evaluation.

### Script Syntax

Script code is imperative and tries to look like a C-family scripting language.
It has all the usual imperative syntax: `if` for conditionals, `for value in list`
to iterate lists, `while condition` for general looping. `fn` is used to define
helper functions and lambda expressions. Functions always take a single parameter,
which is sometimes a tuple (`fn(...) -> ...` desugars to `fn((...)) -> ...` so you
don't need to be explicit about the tuple). Scripts support all the same value
types as the database engine rpcql is embedded in, plus tuples and structs.
Scripts do not support method syntax to avoid confusion with relation expressions.

## Relations & Relation Expressions

The core object of an rpcql query is a relation. Relations are basically just tables,
except that they can also be the result of query operations layered on top of tables
to filter, aggregate, map or combine. A little more formally, relations are ordered
lists of records. A relation expression is any bit of rpcql syntax which evaluates to
a relation type.

A relation expression is equivalent to a regular SQL query in that it generally
supports all the same operations and can do the same sorts of things.

## Records

Records are the equivalent of a row in rpcql. A record is a finite mapping of names
to values of fixed types. They are just like structs in many programming languages.
rpcql also has structs, which differ from records in that records only exist within
the context of relations and relation expressions. By contrast, structs are a scripting
construct.

### Record Syntax

The syntax for a literal record looks like:

```
{field1: <value>, field2: <value>}
```

Records also support several syntactic forms for generating records in terms of
other records. You can rename record fields with

```
old_rec { old_field => new_field }
```

If you want to generate a record with a subset of fields from an existing record
while preserving the names, you can just directly reference the fields without
having to give them explicit names. For example

```
{old_rec.field1, old_rec.field2}
```

would be a record with the fields `field1` and `field2` with the same types as those
fields in `old_rec`. Any other fields in `old_rec` will be gone. You can also
remove fields from a record by subtracting them

```
old_rec {-field_to_remove1, -field_to_remove2}
```

and you can add new fields by adding them with

```
old_rec {new_field: <value>}
```

You can mix all of the record update syntax operations within a single
record update, so you could do

```
old_rec {new_field: <value>, -field_to_remove, old_name => new_name}
```


## Query Operations

### Filter

```
rel.filter(\r -> r.field1 == 4)
```

The filter operation is equivalent to `WHERE` in SQL.

### Map

```
rel.map(\r -> {foo: r.field1, bar: r.field2})
```

The map operation is the equivalent of `SELECT` in SQL.

### Joins

```
rel1.inner_join(rel2, \(r1, r2) -> r1.rel1_id == r2.rel1_id)
rel1.left_join(rel2, \(r1, r2) -> r1.rel1_id == r2.rel1_id)
rel1.right_join(rel2, \(r1, r2) -> r1.rel1_id == r2.rel1_id)
rel1.outer_join(rel2, \(r1, r2) -> r1.rel1_id == r2.rel1_id)
```

The join operations are the equivalent of their corresponding SQL operation.


## Aggregation

Aggregation expressions are used to fuse multiple records into a single value.
For example, the `max` aggregation function can be used as part of a group by
operation.

```
rel.group_by((:field1, :field2), \r -> {field1: r.field1, field3: max(r.field3)})
```

This would produce records of `field1` and `field3` where all the `field3` values
are the largest within groups selected by `field1` and `field2`.

## Types & Type Syntax

The type system aims to conform to the relational model so that it works
well with existing relational databases. It tries to draw inspiration from
the Hindley Milner family and Rust. Record types look much like record values,
except with type expressions in place of value expressions. They support
record update syntax on record types just like record values do. Concrete
value types are pluggable and based on the engine that rpcql is embedded in,
though they use lower case rather than the capitals that SQL types
use. Tuple types look like tuple values. Relation types are expressed
with the `rel` keyword followed by a type expression for the record
the relation is a relation of.

Function types use `fn(param type) -> return type` for script functions
and `\param type -> return type` syntax for relation expression callbacks.
