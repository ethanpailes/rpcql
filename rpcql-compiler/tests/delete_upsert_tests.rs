use rpcql_compiler::compile;
use rpcql_core::{Catalog, MockDialect, TableSchema, Type};
use std::collections::{BTreeMap, BTreeSet};

fn test_catalog() -> Catalog {
    let mut cols = BTreeMap::new();
    cols.insert("id".to_string(), Type::int());
    cols.insert("email".to_string(), Type::scalar("string"));
    cols.insert("name".to_string(), Type::scalar("string"));
    cols.insert("full".to_string(), Type::scalar("string"));
    let mut tbl = TableSchema::new("users", cols);
    tbl.generated = BTreeSet::from(["full".to_string()]);
    let mut cat = Catalog::new();
    cat.add_table(tbl);
    cat
}

fn expect_err(src: &str, needle: &str) {
    let cat = test_catalog();
    let errs = compile(src, &cat, &MockDialect)
        .expect_err(&format!("expected compile error containing `{needle}` for:\n{src}"));
    assert!(
        errs.iter().any(|d| d.message.contains(needle)),
        "expected `{needle}`, got: {errs:?}"
    );
}

#[test]
fn validates_delete_and_on_conflict_errors() {
    expect_err(
        "import schema::users;\nmodify bad() { users.delete() }\n",
        "requires at least one `.filter(...)`",
    );
    expect_err(
        "import schema::users;\nmodify bad() { users.filter(\\r -> r.id == 1).delete(1) }\n",
        "expects 0 arguments",
    );
    expect_err(
        "import schema::users;\nmodify bad() { users.filter(\\r -> r.id == 1).map(\\r -> { id: r.id }).delete() }\n",
        "only target a single imported base table",
    );
    expect_err(
        "import schema::users;\nmodify bad() { users.filter(\\r -> r.id == 1).delete().on_conflict() }\n",
        "only be called on an `insert`",
    );
    expect_err(
        "import schema::users;\nmodify bad() { users.filter(\\r -> r.id == 1).update(\\r -> r { name: \"x\" }).on_conflict() }\n",
        "only be called on an `insert`",
    );
    expect_err(
        "import schema::users;\nmodify bad() { users.insert({ id: 1, email: \"a\", name: \"n\" }).on_conflict().on_conflict() }\n",
        "more than once",
    );
    expect_err(
        "import schema::users;\nmodify bad() { users.insert({ id: 1, email: \"a\", name: \"n\" }).returning(\\r -> { id: r.id }).on_conflict() }\n",
        "before `returning`",
    );
    expect_err(
        "import schema::users;\nmodify bad() { users.insert({ id: 1, email: \"a\", name: \"n\" }).on_conflict(:nope) }\n",
        "unknown conflict target column",
    );
    expect_err(
        "import schema::users;\nmodify bad() { users.insert({ id: 1, email: \"a\", name: \"n\" }).on_conflict(:email, :email) }\n",
        "duplicate conflict target column",
    );
    expect_err(
        "import schema::users;\nmodify bad() { users.insert({ id: 1, email: \"a\", name: \"n\" }).on_conflict(:email, \\(e, x) -> e) }\n",
        "must assign at least one column",
    );
    expect_err(
        "import schema::users;\nmodify bad() { users.insert({ id: 1, email: \"a\", name: \"n\" }).on_conflict(:email, \\(e, x) -> e { full: x.name }) }\n",
        "generated column",
    );
}

#[test]
fn validates_bulk_insert_errors() {
    expect_err(
        "import schema::users;\nstruct Empty {}\nmodify bad(rows: List<Empty>) { users.insert(rows) }\n",
        "at least one field",
    );
    expect_err(
        "import schema::users;\nmodify bad(rows: List<int>) { users.insert(rows) }\n",
        "expects `List<Struct>`",
    );
    expect_err(
        "import schema::users;\nmodify bad() { users.insert([]) }\n",
        "cannot infer element struct type",
    );
    expect_err(
        "import schema::users;\nstruct Bad { id: int, email: string, name: string, extra: int }\nmodify bad(rows: List<Bad>) { users.insert(rows) }\n",
        "unknown column `extra`",
    );
    expect_err(
        "import schema::users;\nstruct Missing { id: int }\nmodify bad(rows: List<Missing>) { users.insert(rows) }\n",
        "missing required column",
    );
    expect_err(
        "import schema::users;\nstruct WithGen { id: int, email: string, name: string, full: string }\nmodify bad(rows: List<WithGen>) { users.insert(rows) }\n",
        "generated column",
    );
}
