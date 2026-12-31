mod backend;
mod config;
mod go;
mod interface;
mod java;
mod kotlin;
mod python;
mod rust;
mod typescript;

use backend::{GenContext, LanguageBackend};
use clap::{Parser, ValueEnum};
use config::Config;
use interface::{InterfaceSchema, EXPECTED_FORMAT_VERSION};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, ValueEnum)]
enum LangArg {
    Rust,
    Go,
    Python,
    Java,
    Kotlin,
    #[value(name = "typescript")]
    TypeScript,
}

#[derive(Parser)]
#[command(
    name = "rpcql-gen",
    about = "Standalone code generator for rpcql modules (shells out to rpcqlc)"
)]
struct Cli {
    /// Path to the input `.rpcql` source file (mutually exclusive with `--interface-json`).
    #[arg(required_unless_present = "interface_json", conflicts_with = "interface_json")]
    source: Option<PathBuf>,

    /// Path to a pre-generated `interface.json` (skips invoking `rpcqlc`).
    #[arg(long = "interface-json")]
    interface_json: Option<PathBuf>,

    /// Path to a pre-generated `.rpcqlc` module file (required with `--interface-json` for SQLite).
    #[arg(long = "module-in")]
    module_in: Option<PathBuf>,

    /// Target programming language backend.
    #[arg(long, value_enum, default_value_t = LangArg::Rust)]
    lang: LangArg,

    /// Target database dialect (passed to `rpcqlc` and selects the generated client flavor).
    #[arg(long)]
    dialect: Option<String>,

    /// Path to an external backend executable (passed through to `rpcqlc --backend`).
    #[arg(long)]
    backend: Option<PathBuf>,

    /// Target database driver (e.g. `rusqlite`/`rpcql-sqlite`; `tokio-postgres`/`postgres`/`sqlx`; `pgx`/`database-sql`; `psycopg`/`psycopg-async`; `jdbc`; `pg`).
    #[arg(long)]
    driver: Option<String>,

    /// Path to one or more SQL DDL setup files (passed through to `rpcqlc`).
    #[arg(long = "ddl", conflicts_with = "schema_json")]
    ddl: Vec<PathBuf>,

    /// Path to a canonical `schema.json` catalog file (passed through to `rpcqlc`).
    #[arg(long = "schema-json", conflicts_with = "ddl")]
    schema_json: Option<PathBuf>,

    /// Write generated source code to this path (defaults to stdout; single-module only).
    #[arg(short = 'o', long = "out", conflicts_with = "out_dir")]
    out: Option<PathBuf>,

    /// Write a multi-module generated file tree into this directory.
    #[arg(long = "out-dir", conflicts_with = "out")]
    out_dir: Option<PathBuf>,

    /// Go import path prefix pointing to `--out-dir` (e.g. `example.com/app/internal/rpcql`).
    /// Auto-detected from `go.mod` when omitted.
    #[arg(long = "go-import-prefix")]
    go_import_prefix: Option<String>,

    /// Path to `rpcql-gen.toml` (auto-loaded from `./rpcql-gen.toml` if present).
    #[arg(long = "config")]
    config: Option<PathBuf>,

    /// Override the generated client struct/class name.
    #[arg(long = "client-name")]
    client_name: Option<String>,

    /// Override the generated Go, Java, or Kotlin package name.
    #[arg(long = "package-name")]
    package_name: Option<String>,

    /// Module name (defaults to source file stem; passed through to `rpcqlc --module-name`).
    #[arg(long = "module-name")]
    module_name: Option<String>,

    /// Target PostgreSQL wrapper schema `rpcql_<hash12>` (and pass `--pg-versioned` to `rpcqlc`).
    #[arg(long = "pg-versioned", conflicts_with = "pg_schema")]
    pg_versioned: bool,

    /// Custom PostgreSQL schema containing generated wrapper functions (defaults to `rpcql`).
    #[arg(long = "pg-schema")]
    pg_schema: Option<String>,

    /// Pass `--pg-sql-out` through to `rpcqlc` to emit PostgreSQL SQL wrappers in the same step.
    #[arg(long = "pg-sql-out")]
    pg_sql_out: Option<PathBuf>,

    /// Path to the `rpcqlc` compiler binary (defaults to `rpcqlc` on `PATH`).
    #[arg(long = "rpcqlc", default_value = "rpcqlc")]
    rpcqlc: PathBuf,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("error: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<(), String> {
    let config = Config::load(cli.config.as_deref())?;

    let (interface_raw, module_json, default_mod_name) = if let Some(iface_path) =
        &cli.interface_json
    {
        let raw = fs::read_to_string(iface_path)
            .map_err(|e| format!("failed to read `{}`: {e}", iface_path.display()))?;
        let mod_raw = match &cli.module_in {
            Some(p) => Some(
                fs::read_to_string(p)
                    .map_err(|e| format!("failed to read `{}`: {e}", p.display()))?,
            ),
            None => None,
        };
        let stem = iface_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("module")
            .to_string();
        (raw, mod_raw, stem)
    } else {
        let source = cli
            .source
            .as_deref()
            .ok_or_else(|| "expected `.rpcql` source path or `--interface-json`".to_string())?;
        let dialect = cli
            .dialect
            .as_deref()
            .ok_or_else(|| "`--dialect` is required when compiling from `.rpcql` source".to_string())?;
        let (iface_raw, mod_raw) = invoke_rpcqlc(&cli, source, dialect)?;
        let stem = source
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("module")
            .to_string();
        (iface_raw, mod_raw, stem)
    };

    let interface: InterfaceSchema = serde_json::from_str(&interface_raw)
        .map_err(|e| format!("failed to parse interface.json: {e}"))?;
    if interface.format_version != EXPECTED_FORMAT_VERSION {
        return Err(format!(
            "unsupported interface.json format_version {} (expected {EXPECTED_FORMAT_VERSION})",
            interface.format_version
        ));
    }
    if let Some(flag_dialect) = cli.dialect.as_deref()
        && flag_dialect != interface.dialect
    {
        return Err(format!(
            "`--dialect {flag_dialect}` does not match interface.json dialect `{}`",
            interface.dialect
        ));
    }

    let interface = backend::normalize_interface(interface);

    let backend: &dyn LanguageBackend = match cli.lang {
        LangArg::Rust => &rust::RustBackend,
        LangArg::Go => &go::GoBackend,
        LangArg::Python => &python::PythonBackend,
        LangArg::Java => &java::JavaBackend,
        LangArg::Kotlin => &kotlin::KotlinBackend,
        LangArg::TypeScript => &typescript::TypeScriptBackend,
    };
    let driver = match &cli.driver {
        Some(d) => {
            backend.validate_driver(&interface.dialect, d)?;
            d.as_str()
        }
        None => backend.default_driver(&interface.dialect)?,
    };
    let _ = backend.name();

    let pg_schema = if cli.pg_versioned {
        let prefix: String = interface.content_hash.chars().take(12).collect();
        if prefix.chars().count() < 12 {
            return Err(format!(
                "interface.json content_hash `{}` is too short for `--pg-versioned`",
                interface.content_hash
            ));
        }
        format!("rpcql_{prefix}")
    } else {
        cli.pg_schema.clone().unwrap_or_else(|| "rpcql".to_string())
    };

    let module_name = cli.module_name.as_deref().unwrap_or(&default_mod_name);
    let detected_go_prefix = if cli.go_import_prefix.is_some() {
        cli.go_import_prefix.clone()
    } else if matches!(cli.lang, LangArg::Go) {
        cli.out_dir.as_deref().and_then(detect_go_import_path)
    } else {
        None
    };
    let ctx = GenContext {
        module_name,
        client_name_override: cli.client_name.as_deref(),
        package_name_override: cli.package_name.as_deref(),
        interface: &interface,
        all_interface: &interface,
        current_module: &[],
        shared_module_expr: None,
        go_import_prefix: detected_go_prefix.as_deref(),
        module_json: module_json.as_deref(),
        driver,
        pg_schema: &pg_schema,
        config: &config,
    };

    if let Some(out_dir) = &cli.out_dir {
        let files = backend.generate_multi(&ctx)?;
        for (rel_path, content) in files {
            let full_path = out_dir.join(&rel_path);
            if let Some(parent) = full_path.parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("failed to create `{}`: {e}", parent.display()))?;
            }
            fs::write(&full_path, content)
                .map_err(|e| format!("failed to write `{}`: {e}", full_path.display()))?;
        }
        return Ok(());
    }

    if backend::is_multi_module(&interface) {
        return Err(
            "this rpcql module contains submodules; pass `--out-dir <dir>` instead of `-o` / stdout"
                .to_string(),
        );
    }

    let generated = backend.generate(&ctx)?;
    if let Some(out_path) = &cli.out {
        if let Some(parent) = out_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create `{}`: {e}", parent.display()))?;
        }
        fs::write(out_path, generated)
            .map_err(|e| format!("failed to write `{}`: {e}", out_path.display()))?;
    } else {
        print!("{generated}");
    }
    Ok(())
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !out.has_root() {
                    out.push(comp.as_os_str());
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    out
}

fn detect_go_import_path(dest_dir: &Path) -> Option<String> {
    let raw_abs = if dest_dir.is_absolute() {
        dest_dir.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(dest_dir)
    };
    let abs = normalize_path(&raw_abs);
    for ancestor in abs.ancestors() {
        let go_mod = ancestor.join("go.mod");
        if go_mod.is_file() {
            let content = fs::read_to_string(&go_mod).ok()?;
            for line in content.lines() {
                let trimmed = line.trim();
                if let Some(rest) = trimmed.strip_prefix("module ") {
                    let mod_path = rest.split_whitespace().next()?.trim_matches('"');
                    let rel = abs.strip_prefix(ancestor).ok()?;
                    let rel_str = rel
                        .components()
                        .map(|c| c.as_os_str().to_string_lossy().into_owned())
                        .collect::<Vec<_>>()
                        .join("/");
                    return if rel_str.is_empty() {
                        Some(mod_path.to_string())
                    } else {
                        Some(format!("{mod_path}/{rel_str}"))
                    };
                }
            }
        }
    }
    None
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Result<Self, String> {
        let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("rpcql_gen_{}_{n}", std::process::id()));
        fs::create_dir_all(&dir)
            .map_err(|e| format!("failed to create temp dir `{}`: {e}", dir.display()))?;
        Ok(Self(dir))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn invoke_rpcqlc(
    cli: &Cli,
    source: &Path,
    dialect: &str,
) -> Result<(String, Option<String>), String> {
    let tmp = TempDir::new()?;
    let iface_path = tmp.0.join("interface.json");
    let mod_path = tmp.0.join("module.rpcqlc");
    let needs_module = matches!(dialect, "sqlite" | "mysql" | "mariadb");

    let mut cmd = Command::new(&cli.rpcqlc);
    cmd.arg("compile")
        .arg(source)
        .args(["--dialect", dialect])
        .arg("--interface-out")
        .arg(&iface_path);

    if let Some(backend) = &cli.backend {
        cmd.arg("--backend").arg(backend);
    }
    if needs_module {
        cmd.arg("--module-out").arg(&mod_path);
    }
    for ddl in &cli.ddl {
        cmd.arg("--ddl").arg(ddl);
    }
    if let Some(sj) = &cli.schema_json {
        cmd.arg("--schema-json").arg(sj);
    }
    if let Some(sql_out) = &cli.pg_sql_out {
        cmd.arg("--pg-sql-out").arg(sql_out);
        if cli.pg_versioned {
            cmd.arg("--pg-versioned");
        }
    }
    if let Some(mname) = &cli.module_name {
        cmd.arg("--module-name").arg(mname);
    }

    let output = cmd.output().map_err(|e| {
        format!(
            "failed to invoke `{}`: {e} (pass `--rpcqlc <path>` if it is not on PATH)",
            cli.rpcqlc.display()
        )
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(format!(
            "`rpcqlc` exited with {}:\n{}{}",
            output.status,
            stderr.trim(),
            if stdout.trim().is_empty() {
                String::new()
            } else {
                format!("\n{}", stdout.trim())
            }
        ));
    }

    let iface_raw = fs::read_to_string(&iface_path)
        .map_err(|e| format!("failed to read `rpcqlc` output `{}`: {e}", iface_path.display()))?;
    let mod_raw = if needs_module {
        Some(fs::read_to_string(&mod_path).map_err(|e| {
            format!("failed to read `rpcqlc` module `{}`: {e}", mod_path.display())
        })?)
    } else {
        None
    };
    Ok((iface_raw, mod_raw))
}
