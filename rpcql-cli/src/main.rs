use clap::{Args, Parser, Subcommand, ValueEnum};
use rpcql_core::{Catalog, Dialect};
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
}

#[derive(Clone, Copy, ValueEnum)]
enum DialectArg {
    Sqlite,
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
    }
}

fn run_compile(args: CompileArgs) -> Result<(), String> {
    let source = fs::read_to_string(&args.source)
        .map_err(|e| format!("failed to read `{}`: {e}", args.source.display()))?;

    let dialect = match args.dialect {
        DialectArg::Sqlite => SqliteDialect,
    };

    let catalog = if let Some(json_path) = &args.schema_json {
        let raw = fs::read_to_string(json_path)
            .map_err(|e| format!("failed to read `{}`: {e}", json_path.display()))?;
        serde_json::from_str::<Catalog>(&raw)
            .map_err(|e| format!("failed to parse schema JSON `{}`: {e}", json_path.display()))?
    } else if !args.ddl.is_empty() {
        let mut combined = String::new();
        for p in &args.ddl {
            let chunk = fs::read_to_string(p)
                .map_err(|e| format!("failed to read DDL `{}`: {e}", p.display()))?;
            combined.push_str(&chunk);
            combined.push('\n');
        }
        dialect
            .load_schema_ddl(&combined)
            .map_err(|e| format!("failed to load DDL: {e}"))?
    } else {
        return Err("either `--ddl <file>` or `--schema-json <file>` must be provided".to_string());
    };

    let output = rpcql_compiler::compile(&source, &catalog, &dialect).map_err(|errs| {
        errs.iter()
            .map(|d| d.format(&source))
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

    Ok(())
}
