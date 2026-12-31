mod explain;
mod mysql_test;
mod pg_test;

use clap::{Args, Parser, Subcommand, ValueEnum};
use rpcql_core::{
    Catalog, Dialect, load_catalog_from_ddl_files, load_catalog_from_json_file,
};
use rpcql_mysql::MysqlDialect;
use rpcql_pg::PgDialect;
use rpcql_sqlite::SqliteDialect;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(name = "rpcqlc", about = "Offline compiler for rpcql queries")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Compile an rpcql module against a database schema (offline).
    Compile(CompileArgs),
    /// Compile and run all `suite` tests in an rpcql project.
    Test(TestArgs),
    /// Lower a `query` or `modify` entry point to SQL and optionally run EXPLAIN against a database.
    Explain(explain::ExplainArgs),
}

#[derive(Args)]
struct TestArgs {
    /// Path to the entry `.rpcql` source file (all sibling/nested `.rpcql` files are also discovered).
    source: PathBuf,

    /// Target database dialect.
    #[arg(long, value_enum, default_value_t = DialectArg::Sqlite)]
    dialect: DialectArg,

    /// Path to one or more SQL DDL setup files (e.g. `CREATE TABLE ...`).
    #[arg(long = "ddl", required = true)]
    ddl: Vec<PathBuf>,

    /// Optional substring filter applied to `<suite>::<test> [case]` names.
    #[arg(long)]
    filter: Option<String>,

    /// Database connection URL (required for `postgres` and `mysql`; also reads `RPCQL_TEST_DB_URL`).
    #[arg(long = "db-url")]
    db_url: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum DialectArg {
    Sqlite,
    Postgres,
    Mysql,
}

#[derive(Args)]
struct CompileArgs {
    /// Path to the input `.rpcql` source file.
    source: PathBuf,

    /// Target database dialect.
    #[arg(long, value_enum, default_value_t = DialectArg::Sqlite)]
    dialect: DialectArg,

    /// Path to one or more SQL DDL setup files (e.g. `CREATE TABLE ...`).
    #[arg(long = "ddl", conflicts_with = "schema_json")]
    ddl: Vec<PathBuf>,

    /// Path to a canonical `schema.json` catalog file.
    #[arg(long = "schema-json", conflicts_with = "ddl")]
    schema_json: Option<PathBuf>,

    /// Write the resolved `interface.json` to this path (defaults to stdout).
    #[arg(long = "interface-out")]
    interface_out: Option<PathBuf>,

    /// Write the serialized `CompiledModule` artifact to this path.
    #[arg(long = "module-out")]
    module_out: Option<PathBuf>,

    /// Write generated PostgreSQL `CREATE FUNCTION` wrapper SQL (requires `--dialect postgres`).
    #[arg(long = "pg-sql-out")]
    pg_sql_out: Option<PathBuf>,

    /// Module name stored in `rpcql.modules` when using `--pg-sql-out` (defaults to source file stem).
    #[arg(long = "module-name")]
    module_name: Option<String>,

    /// Emit PostgreSQL wrapper functions into a content-hash versioned schema (`rpcql_<hash12>`)
    /// so old and new versions can coexist during rolling deploys (requires `--pg-sql-out`).
    #[arg(long = "pg-versioned", requires = "pg_sql_out")]
    pg_versioned: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Command::Compile(args) => match run_compile(args) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("{msg}");
                ExitCode::FAILURE
            }
        },
        Command::Test(args) => match run_test(args) {
            Ok(all_passed) => {
                if all_passed {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                }
            }
            Err(msg) => {
                eprintln!("error: {msg}");
                ExitCode::FAILURE
            }
        },
        Command::Explain(args) => match explain::run_explain(args) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("error: {msg}");
                ExitCode::FAILURE
            }
        },
    }
}

pub(crate) fn load_catalog_from_paths(
    ddl: &[PathBuf],
    schema_json: Option<&std::path::Path>,
    dialect: &dyn Dialect,
) -> Result<Catalog, String> {
    if let Some(json_path) = schema_json {
        load_catalog_from_json_file(json_path)
    } else if !ddl.is_empty() {
        load_catalog_from_ddl_files(ddl, dialect)
    } else {
        Err("either `--ddl <file>` or `--schema-json <file>` must be provided".to_string())
    }
}

fn load_catalog(args: &CompileArgs, dialect: &dyn Dialect) -> Result<Catalog, String> {
    load_catalog_from_paths(&args.ddl, args.schema_json.as_deref(), dialect)
}

pub(crate) fn format_diagnostics(
    errs: &[rpcql_compiler::Diagnostic],
    loader: &rpcql_compiler::FsModuleLoader,
    entry_source: &str,
) -> String {
    errs.iter()
        .map(|d| {
            if let Some(m) = &d.module
                && let Some(path) = loader.resolve_path(m)
                && let Ok(mod_src) = fs::read_to_string(&path)
            {
                d.format_in_file(&path.display().to_string(), &mod_src)
            } else {
                d.format(entry_source)
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn run_compile(args: CompileArgs) -> Result<(), String> {
    if args.pg_sql_out.is_some() && args.dialect != DialectArg::Postgres {
        return Err("`--pg-sql-out` can only be used with `--dialect postgres`".to_string());
    }

    let source = fs::read_to_string(&args.source)
        .map_err(|e| format!("failed to read `{}`: {e}", args.source.display()))?;
    let root_dir = args
        .source
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let loader = rpcql_compiler::FsModuleLoader::new(root_dir);

    let output = match args.dialect {
        DialectArg::Sqlite => {
            let catalog = load_catalog(&args, &SqliteDialect)?;
            rpcql_compiler::compile_with_loader(&source, &loader, &catalog, &SqliteDialect)
        }
        DialectArg::Postgres => {
            let catalog = load_catalog(&args, &PgDialect)?;
            rpcql_compiler::compile_with_loader(&source, &loader, &catalog, &PgDialect)
        }
        DialectArg::Mysql => {
            let catalog = load_catalog(&args, &MysqlDialect)?;
            rpcql_compiler::compile_with_loader(&source, &loader, &catalog, &MysqlDialect)
        }
    }
    .map_err(|errs| {
        errs.iter()
            .map(|d| {
                if let Some(m) = &d.module
                    && let Some(path) = loader.resolve_path(m)
                    && let Ok(mod_src) = fs::read_to_string(&path)
                {
                    d.format_in_file(&path.display().to_string(), &mod_src)
                } else {
                    d.format(&source)
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    })?;

    let iface_json = serde_json::to_string_pretty(&output.interface)
        .map_err(|e| format!("failed to serialize interface.json: {e}"))?;

    if let Some(out_path) = &args.interface_out {
        fs::write(out_path, format!("{iface_json}\n"))
            .map_err(|e| format!("failed to write `{}`: {e}", out_path.display()))?;
    } else {
        println!("{iface_json}");
    }

    if let Some(mod_path) = &args.module_out {
        let mod_json = serde_json::to_string(&output.module)
            .map_err(|e| format!("failed to serialize compiled module: {e}"))?;
        fs::write(mod_path, mod_json)
            .map_err(|e| format!("failed to write `{}`: {e}", mod_path.display()))?;
    }

    if let Some(sql_path) = &args.pg_sql_out {
        let mod_name = args
            .module_name
            .clone()
            .or_else(|| {
                args.source
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(String::from)
            })
            .unwrap_or_else(|| "default".to_string());
        let sql = if args.pg_versioned {
            rpcql_pg::emit_sql_wrappers_versioned(&mod_name, &output.module)
        } else {
            rpcql_pg::emit_sql_wrappers(&mod_name, &output.module)
        }
        .map_err(|e| format!("failed to emit PostgreSQL wrapper SQL: {e}"))?;
        fs::write(sql_path, sql)
            .map_err(|e| format!("failed to write `{}`: {e}", sql_path.display()))?;
    }

    Ok(())
}

fn collect_project_rpcql_files(
    dir: &std::path::Path,
    root: &std::path::Path,
    entry: &std::path::Path,
    out: &mut Vec<(Vec<String>, String)>,
) -> Result<(), String> {
    let entries =
        fs::read_dir(dir).map_err(|e| format!("failed to read `{}`: {e}", dir.display()))?;
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with('.') || matches!(name, "target" | "node_modules") {
            continue;
        }
        if path.is_dir() {
            collect_project_rpcql_files(&path, root, entry, out)?;
        } else if path.extension().and_then(|e| e.to_str()) == Some("rpcql") && path != entry {
            let rel = path
                .strip_prefix(root)
                .map_err(|e| format!("failed to strip prefix: {e}"))?;
            let mut segs: Vec<String> = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect();
            if let Some(last) = segs.last_mut()
                && let Some(stem) = last.strip_suffix(".rpcql")
            {
                *last = stem.to_string();
            }
            let text = fs::read_to_string(&path)
                .map_err(|e| format!("failed to read `{}`: {e}", path.display()))?;
            out.push((segs, text));
        }
    }
    Ok(())
}

fn run_test(args: TestArgs) -> Result<bool, String> {
    let db_url = args
        .db_url
        .or_else(|| std::env::var("RPCQL_TEST_DB_URL").ok());
    if matches!(args.dialect, DialectArg::Postgres | DialectArg::Mysql) && db_url.is_none() {
        return Err(
            "`--db-url <url>` (or `RPCQL_TEST_DB_URL`) is required to run `rpcql test` against PostgreSQL or MySQL/MariaDB"
                .to_string(),
        );
    }
    let mut ddl_sql = String::new();
    for ddl_path in &args.ddl {
        let chunk = fs::read_to_string(ddl_path)
            .map_err(|e| format!("failed to read DDL `{}`: {e}", ddl_path.display()))?;
        ddl_sql.push_str(&chunk);
        ddl_sql.push('\n');
    }
    let source = fs::read_to_string(&args.source)
        .map_err(|e| format!("failed to read `{}`: {e}", args.source.display()))?;
    let root_dir = args
        .source
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let mut extras = Vec::new();
    collect_project_rpcql_files(root_dir, root_dir, &args.source, &mut extras)?;
    let loader = rpcql_compiler::FsModuleLoader::new(root_dir);

    let format_diags = |diags: Vec<rpcql_compiler::Diagnostic>| {
        diags
            .iter()
            .map(|d| d.format(&source))
            .collect::<Vec<_>>()
            .join("\n")
    };

    let summary = match args.dialect {
        DialectArg::Sqlite => {
            let catalog = load_catalog_from_ddl_files(&args.ddl, &SqliteDialect)?;
            let plan =
                rpcql_compiler::compile_for_tests(&source, extras, &loader, &catalog, &SqliteDialect)
                    .map_err(format_diags)?;
            rpcql_sqlite::run_test_plan(&plan, &ddl_sql, args.filter.as_deref())?
        }
        DialectArg::Postgres => {
            let catalog = load_catalog_from_ddl_files(&args.ddl, &PgDialect)?;
            let plan =
                rpcql_compiler::compile_for_tests(&source, extras, &loader, &catalog, &PgDialect)
                    .map_err(format_diags)?;
            pg_test::run_test_plan(&plan, &ddl_sql, db_url.as_deref().unwrap(), args.filter.as_deref())?
        }
        DialectArg::Mysql => {
            let catalog = load_catalog_from_ddl_files(&args.ddl, &MysqlDialect)?;
            let plan =
                rpcql_compiler::compile_for_tests(&source, extras, &loader, &catalog, &MysqlDialect)
                    .map_err(format_diags)?;
            mysql_test::run_test_plan(
                &plan,
                &ddl_sql,
                db_url.as_deref().unwrap(),
                args.filter.as_deref(),
            )?
        }
    };
    for outcome in &summary.outcomes {
        match &outcome.error {
            None => println!("test {} ... ok", outcome.full_name),
            Some(err) => {
                println!("test {} ... FAILED", outcome.full_name);
                for line in err.lines() {
                    println!("    {line}");
                }
            }
        }
    }
    println!(
        "\ntest result: {}. {} passed; {} failed",
        if summary.failed == 0 { "ok" } else { "FAILED" },
        summary.passed,
        summary.failed
    );
    Ok(summary.failed == 0)
}
