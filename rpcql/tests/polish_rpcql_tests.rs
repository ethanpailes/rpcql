use rpcql::config::{
    CONFIG_FILE_NAME, CodegenConfig, DialectTypesConfig, Lang, LoadedProject, PostgresConfig,
    ProjectConfig, discover_config_from, load_project, load_project_file, load_project_from,
    render_init_template,
};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

fn rpcql_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rpcql"))
}

fn ensure_sibling_tools() {
    let rpcql = rpcql_bin();
    let dir = rpcql.parent().unwrap();
    for tool in ["rpcqlc", "rpcql-gen"] {
        let bin = dir.join(format!("{tool}{}", std::env::consts::EXE_SUFFIX));
        assert!(
            bin.exists(),
            "expected `{}` to exist next to `rpcql`; run `cargo build -p rpcqlc -p rpcql-gen` first",
            bin.display()
        );
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rpcql_polish_{name}_{}_{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_file(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

fn write_executable(path: &Path, contents: &str) {
    write_file(path, contents);
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn run_rpcql(cwd: &Path, args: &[&str]) -> Output {
    Command::new(rpcql_bin())
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("failed to execute rpcql")
}

/// Writes a fake tool script that records each argv element on its own line to `log_path`.
fn write_argv_recorder(script_path: &Path, log_path: &Path, exit_code: i32, stdout: &str, stderr: &str) {
    let script = format!(
        "#!/bin/sh\n: > '{}'\nfor arg in \"$@\"; do printf '%s\\n' \"$arg\" >> '{}'; done\n{stdout_cmd}{stderr_cmd}exit {exit_code}\n",
        log_path.display(),
        log_path.display(),
        stdout_cmd = if stdout.is_empty() {
            String::new()
        } else {
            format!("printf '%s' '{stdout}'\n")
        },
        stderr_cmd = if stderr.is_empty() {
            String::new()
        } else {
            format!("printf '%s' '{stderr}' >&2\n")
        },
    );
    write_executable(script_path, &script);
}

fn read_recorded_args(log_path: &Path) -> Vec<String> {
    fs::read_to_string(log_path)
        .unwrap()
        .lines()
        .map(String::from)
        .collect()
}

fn flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.windows(2)
        .find(|w| w[0] == flag)
        .map(|w| w[1].as_str())
}

// ============================================================================
// config.rs helper & parsing tests
// ============================================================================

#[test]
fn config_lang_metadata_all_six_variants() {
    let cases = [
        (Lang::Rust, "rust", "rs", "src/rpcql"),
        (Lang::Go, "go", "go", "internal/rpcql"),
        (Lang::Python, "python", "py", "src/rpcql"),
        (Lang::Java, "java", "java", "src/main/java/rpcql"),
        (Lang::Kotlin, "kotlin", "kt", "src/main/kotlin/rpcql"),
        (Lang::TypeScript, "typescript", "ts", "src/rpcql"),
    ];
    for (lang, name, ext, default_dir) in cases {
        assert_eq!(lang.as_str(), name);
        assert_eq!(lang.file_extension(), ext);
        assert_eq!(lang.default_out_dir(), default_dir);
    }
}

#[test]
fn config_defaults_and_out_dir_override() {
    let pg = PostgresConfig::default();
    assert_eq!(pg.sql_out, PathBuf::from("rpcql/sql"));
    assert!(pg.versioned);

    let mut cg = CodegenConfig::default();
    assert_eq!(cg.lang, Lang::Rust);
    assert_eq!(cg.driver, None);
    assert_eq!(cg.out, None);
    assert_eq!(cg.out_dir(), PathBuf::from("src/rpcql"));

    cg.lang = Lang::Go;
    assert_eq!(cg.out_dir(), PathBuf::from("internal/rpcql"));

    cg.lang = Lang::Java;
    assert_eq!(cg.out_dir(), PathBuf::from("src/main/java/rpcql"));

    cg.lang = Lang::Kotlin;
    assert_eq!(cg.out_dir(), PathBuf::from("src/main/kotlin/rpcql"));

    cg.out = Some(PathBuf::from("custom/gen"));
    assert_eq!(cg.out_dir(), PathBuf::from("custom/gen"));
}

#[test]
fn config_loaded_project_resolve_and_backend() {
    let cfg: ProjectConfig = toml::from_str("dialect = \"sqlite\"\n").unwrap();
    let project = LoadedProject {
        root: PathBuf::from("/workspace/app"),
        config: cfg,
    };
    assert_eq!(
        project.resolve(Path::new("db/schema.sql")),
        PathBuf::from("/workspace/app/db/schema.sql")
    );
    assert_eq!(
        project.resolve(Path::new("/etc/schema.sql")),
        PathBuf::from("/etc/schema.sql")
    );
    assert_eq!(project.resolve_backend(), None);

    let cfg_rel: ProjectConfig =
        toml::from_str("dialect = \"custom\"\nbackend = \"bin/drv\"\n").unwrap();
    let project_rel = LoadedProject {
        root: PathBuf::from("/workspace/app"),
        config: cfg_rel,
    };
    assert_eq!(
        project_rel.resolve_backend(),
        Some(PathBuf::from("/workspace/app/bin/drv"))
    );

    let cfg_abs: ProjectConfig =
        toml::from_str("dialect = \"custom\"\nbackend = \"/usr/local/bin/drv\"\n").unwrap();
    let project_abs = LoadedProject {
        root: PathBuf::from("/workspace/app"),
        config: cfg_abs,
    };
    assert_eq!(
        project_abs.resolve_backend(),
        Some(PathBuf::from("/usr/local/bin/drv"))
    );
}

#[test]
fn config_render_gen_config_omits_none_and_includes_overrides() {
    let mut cfg: ProjectConfig = toml::from_str("dialect = \"postgres\"\n").unwrap();
    let empty_rendered = cfg.render_gen_config().unwrap();
    assert!(!empty_rendered.contains("client_name"), "{empty_rendered}");
    assert!(!empty_rendered.contains("package_name"), "{empty_rendered}");

    cfg.codegen.rust.client_name = Some("RustDb".to_string());
    cfg.codegen.rust.dialects.insert(
        "postgres".to_string(),
        DialectTypesConfig {
            types: BTreeMap::from([("uuid".to_string(), "my::Uuid".to_string())]),
        },
    );
    cfg.codegen.go.package_name = Some("dbpkg".to_string());
    cfg.codegen.java.client_name = Some("JavaDb".to_string());
    cfg.codegen.java.package_name = Some("com.example.db".to_string());
    cfg.codegen.kotlin.package_name = Some("com.example.ktdb".to_string());
    cfg.codegen.python.client_name = Some("PyDb".to_string());
    cfg.codegen.typescript.client_name = Some("TsDb".to_string());

    let rendered = cfg.render_gen_config().unwrap();
    let parsed: toml::Value = toml::from_str(&rendered).expect("rendered config must be valid TOML");
    assert_eq!(parsed["rust"]["client_name"].as_str(), Some("RustDb"));
    assert_eq!(parsed["rust"]["postgres"]["types"]["uuid"].as_str(), Some("my::Uuid"));
    assert_eq!(parsed["go"]["package_name"].as_str(), Some("dbpkg"));
    assert!(parsed["go"].get("client_name").is_none());
    assert_eq!(parsed["java"]["client_name"].as_str(), Some("JavaDb"));
    assert_eq!(parsed["java"]["package_name"].as_str(), Some("com.example.db"));
    assert_eq!(parsed["kotlin"]["package_name"].as_str(), Some("com.example.ktdb"));
    assert_eq!(parsed["python"]["client_name"].as_str(), Some("PyDb"));
    assert_eq!(parsed["typescript"]["client_name"].as_str(), Some("TsDb"));
}

#[test]
fn config_render_init_template_all_langs_and_dialects_parse_back() {
    let langs = [
        Lang::Rust,
        Lang::Go,
        Lang::Python,
        Lang::Java,
        Lang::Kotlin,
        Lang::TypeScript,
    ];
    let dialects = ["sqlite", "postgres", "mysql", "mariadb", "customdb"];

    for lang in langs {
        for dialect in dialects {
            let tpl = render_init_template(dialect, None, lang, "schema.sql", None);
            let parsed: ProjectConfig = toml::from_str(&tpl)
                .unwrap_or_else(|e| panic!("failed to parse template for {lang:?}/{dialect}: {e}\n{tpl}"));
            assert_eq!(parsed.dialect, dialect);
            assert_eq!(parsed.codegen.lang, lang);
            assert_eq!(parsed.schema, PathBuf::from("schema.sql"));
            assert_eq!(parsed.backend, None);
            assert_eq!(parsed.codegen.driver, None);
            assert_eq!(
                tpl.contains("[postgres]"),
                dialect == "postgres",
                "unexpected [postgres] presence for {lang:?}/{dialect}:\n{tpl}"
            );
            if dialect == "customdb" {
                assert!(tpl.contains("# driver = \"...\""), "{tpl}");
            }

            let tpl_with_opts = render_init_template(
                dialect,
                Some("./bin/my-backend"),
                lang,
                "db/init.sql",
                Some("custom-drv"),
            );
            let parsed_opts: ProjectConfig = toml::from_str(&tpl_with_opts).unwrap();
            assert_eq!(parsed_opts.backend, Some(PathBuf::from("./bin/my-backend")));
            assert_eq!(parsed_opts.schema, PathBuf::from("db/init.sql"));
            assert_eq!(parsed_opts.codegen.driver.as_deref(), Some("custom-drv"));
        }
    }
}

#[test]
fn config_render_init_template_escapes_special_characters() {
    let schema = r#"dir with spaces/"quoted"\schema.sql"#;
    let backend = r#"path/with "quotes" and \slash"#;
    let tpl = render_init_template("sqlite", Some(backend), Lang::Rust, schema, None);
    let parsed: ProjectConfig = toml::from_str(&tpl).expect("escaped template must parse");
    assert_eq!(parsed.schema, PathBuf::from(schema));
    assert_eq!(parsed.backend, Some(PathBuf::from(backend)));
}

#[test]
fn config_load_project_file_errors_and_deny_unknown_fields() {
    let dir = TempDir::new("cfg_errs");

    let missing = dir.path().join("nope.toml");
    let err = load_project_file(&missing).err().expect("expected missing file error");
    assert!(err.contains("failed to read"), "{err}");

    let invalid_cases = [
        ("invalid_toml", "dialect = [\n", "failed to parse"),
        ("missing_dialect", "schema = \"s.sql\"\n", "dialect"),
        ("unknown_top", "dialect = \"sqlite\"\nextra = 1\n", "unknown field"),
        (
            "unknown_postgres",
            "dialect = \"postgres\"\n[postgres]\nbogus = true\n",
            "unknown field",
        ),
        (
            "unknown_codegen",
            "dialect = \"sqlite\"\n[codegen]\nbogus = true\n",
            "unknown field",
        ),
        (
            "unknown_dialect_types",
            "dialect = \"sqlite\"\n[codegen.rust.sqlite]\nbogus = true\n",
            "unknown field",
        ),
        (
            "invalid_lang",
            "dialect = \"sqlite\"\n[codegen]\nlang = \"ruby\"\n",
            "failed to parse",
        ),
        (
            "non_table_in_lang_cfg",
            "dialect = \"sqlite\"\n[codegen.rust]\nnot_a_dialect = \"oops\"\n",
            "failed to parse",
        ),
    ];

    for (name, body, expected_substr) in invalid_cases {
        let p = dir.path().join(format!("{name}.toml"));
        write_file(&p, body);
        let err = load_project_file(&p)
            .err()
            .unwrap_or_else(|| panic!("case {name}: expected parse error"));
        assert!(
            err.contains(expected_substr),
            "case {name}: expected `{expected_substr}` in `{err}`"
        );
    }
}

#[test]
fn config_discover_prefers_nearest_and_skips_directory_named_rpcql_toml() {
    let dir = TempDir::new("discover");
    write_file(&dir.path().join(CONFIG_FILE_NAME), "dialect = \"postgres\"\n");
    // A directory named `rpcql.toml` should not be treated as a config file.
    fs::create_dir_all(dir.path().join("mid").join(CONFIG_FILE_NAME)).unwrap();
    let mid_child = dir.path().join("mid/sub");
    fs::create_dir_all(&mid_child).unwrap();
    assert_eq!(
        discover_config_from(&mid_child).unwrap(),
        dir.path().join(CONFIG_FILE_NAME)
    );

    // Non-existent file path inside the project still discovers the ancestor config.
    let ghost_file = mid_child.join("does_not_exist.rpcql");
    let loaded = load_project_from(&ghost_file).unwrap();
    assert_eq!(loaded.config.dialect, "postgres");

    // A nearer `rpcql.toml` wins over the outer one.
    let inner_cfg = dir.path().join("mid/sub").join(CONFIG_FILE_NAME);
    write_file(&inner_cfg, "dialect = \"sqlite\"\n");
    let inner_loaded = load_project_from(&ghost_file).unwrap();
    assert_eq!(inner_loaded.config.dialect, "sqlite");
    assert_eq!(inner_loaded.root, mid_child);
}

#[test]
fn config_load_project_explicit_missing_and_directory_rejected() {
    let dir = TempDir::new("explicit_cfg");
    let missing = dir.path().join("missing.toml");
    let err1 = load_project(Some(&missing)).err().expect("expected missing config error");
    assert!(err1.contains("not found"), "{err1}");

    let err2 = load_project(Some(dir.path())).err().expect("expected directory config error");
    assert!(err2.contains("not found"), "{err2}");
}

// ============================================================================
// init CLI tests
// ============================================================================

#[test]
fn init_matrix_all_six_langs_by_all_four_dialects() {
    let langs = ["rust", "go", "python", "java", "kotlin", "typescript"];
    let dialects = ["sqlite", "postgres", "mysql", "mariadb"];

    let root = TempDir::new("init_matrix");
    for lang in langs {
        for dialect in dialects {
            let proj = root.path().join(format!("{lang}_{dialect}"));
            let out = run_rpcql(
                root.path(),
                &[
                    "init",
                    proj.to_str().unwrap(),
                    "--dialect",
                    dialect,
                    "--lang",
                    lang,
                ],
            );
            assert!(
                out.status.success(),
                "{lang}/{dialect} stderr: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(proj.join("rpcql/queries.rpcql").is_file());
            let loaded = load_project_file(&proj.join(CONFIG_FILE_NAME)).unwrap();
            assert_eq!(loaded.config.dialect, dialect);
            assert_eq!(loaded.config.codegen.lang.as_str(), lang);
        }
    }

}

#[test]
#[ignore = "BUG: `rpcql init --backend <path>` panics in clap because Cli.backend (global, PathBuf) and InitArgs.backend (String) collide"]
fn init_with_backend_flag_after_subcommand() {
    let root = TempDir::new("init_backend_after");
    let custom = root.path().join("custom_backend");
    let out = run_rpcql(
        root.path(),
        &[
            "init",
            custom.to_str().unwrap(),
            "--dialect",
            "duckdb",
            "--backend",
            "/opt/rpcql-duckdb",
        ],
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let loaded = load_project_file(&custom.join(CONFIG_FILE_NAME)).unwrap();
    assert_eq!(loaded.config.dialect, "duckdb");
    assert_eq!(loaded.config.backend, Some(PathBuf::from("/opt/rpcql-duckdb")));
}

#[test]
fn init_preserves_existing_queries_rpcql_without_config() {
    let dir = TempDir::new("init_keep_entry");
    let entry = dir.path().join("rpcql/queries.rpcql");
    let custom_content = "// keep my existing queries\n";
    write_file(&entry, custom_content);

    let out = run_rpcql(dir.path(), &["init"]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(dir.path().join(CONFIG_FILE_NAME).is_file());
    assert_eq!(fs::read_to_string(&entry).unwrap(), custom_content);
}

#[test]
#[ignore = "BUG: `rpcql --backend <path> init` panics in clap because Cli.backend (global, PathBuf) and InitArgs.backend (String) collide"]
fn init_global_backend_flag_before_subcommand() {
    let dir = TempDir::new("init_global_backend");
    let out = run_rpcql(
        dir.path(),
        &[
            "--backend",
            "/opt/global-backend",
            "init",
            "--dialect",
            "duckdb",
        ],
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let loaded = load_project_file(&dir.path().join(CONFIG_FILE_NAME)).unwrap();
    assert_eq!(
        loaded.config.backend,
        Some(PathBuf::from("/opt/global-backend")),
        "expected global --backend before `init` to be written to rpcql.toml"
    );
}

// ============================================================================
// Missing config / files / tool error tests
// ============================================================================

#[test]
fn cli_errors_on_missing_config_schema_entry_and_tools() {
    let dir = TempDir::new("cli_errs");

    // No rpcql.toml (isolated under /tmp, assuming no rpcql.toml in /tmp or /).
    for sub in [&["check"][..], &["gen"], &["test"], &["explain", "q"]] {
        let out = run_rpcql(dir.path(), sub);
        assert!(!out.status.success(), "expected failure for {sub:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("rpcql.toml"), "{sub:?} stderr: {err}");
    }

    // Missing explicit --config.
    let out = run_rpcql(dir.path(), &["--config", "missing.toml", "check"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("not found"));

    // Invalid explicit --config.
    let bad_cfg = dir.path().join("bad.toml");
    write_file(&bad_cfg, "not valid toml = =");
    let out = run_rpcql(dir.path(), &["--config", bad_cfg.to_str().unwrap(), "check"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("failed to parse"));

    // Valid config, missing schema.
    write_file(&dir.path().join("rpcql.toml"), "dialect = \"sqlite\"\n");
    let out = run_rpcql(dir.path(), &["check"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("schema file"));

    // Schema exists, missing entry.
    write_file(&dir.path().join("schema.sql"), "CREATE TABLE t (id INT);\n");
    let out = run_rpcql(dir.path(), &["check"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("entry query file"));

    // Missing tool binaries.
    write_file(&dir.path().join("rpcql/queries.rpcql"), "");
    let out = run_rpcql(
        dir.path(),
        &["--rpcqlc", "/nonexistent/rpcqlc-bin", "check"],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("failed to invoke"));

    let out = run_rpcql(
        dir.path(),
        &["--rpcql-gen", "/nonexistent/rpcql-gen-bin", "gen"],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("failed to invoke"));
}

// ============================================================================
// Forwarding tests (via fake rpcqlc / rpcql-gen scripts)
// ============================================================================

#[test]
fn check_forwards_config_mariadb_schema_json_and_backend_override() {
    let dir = TempDir::new("fwd_check");
    let outside = dir.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    let proj = dir.path().join("proj");

    write_file(
        &proj.join("rpcql.toml"),
        "dialect = \"mariadb\"\nbackend = \"bin/cfg-backend\"\nschema = \"schema.JSON\"\nentry = \"rpcql/queries.rpcql\"\n",
    );
    write_file(&proj.join("schema.JSON"), "{}");
    write_file(&proj.join("rpcql/queries.rpcql"), "");

    let log = dir.path().join("args.log");
    let fake_rpcqlc = dir.path().join("fake-rpcqlc");
    write_argv_recorder(&fake_rpcqlc, &log, 0, "", "");

    let out = run_rpcql(
        &outside,
        &[
            "--config",
            "../proj/rpcql.toml",
            "--rpcqlc",
            fake_rpcqlc.to_str().unwrap(),
            "check",
        ],
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("checked rpcql/queries.rpcql: ok"));

    let args = read_recorded_args(&log);
    assert_eq!(args[0], "compile");
    assert_eq!(flag_value(&args, "--dialect"), Some("mariadb"));
    assert!(
        flag_value(&args, "--schema-json").is_some_and(|v| v.ends_with("schema.JSON")),
        "args: {args:?}"
    );
    assert!(flag_value(&args, "--ddl").is_none());
    assert!(
        flag_value(&args, "--backend").is_some_and(|v| v.ends_with("proj/bin/cfg-backend")),
        "args: {args:?}"
    );

    // CLI `--backend` overrides `rpcql.toml`.
    let out2 = run_rpcql(
        &outside,
        &[
            "--config",
            "../proj/rpcql.toml",
            "--rpcqlc",
            fake_rpcqlc.to_str().unwrap(),
            "--backend",
            "/opt/cli-backend",
            "check",
        ],
    );
    assert!(out2.status.success());
    let args2 = read_recorded_args(&log);
    assert_eq!(flag_value(&args2, "--backend"), Some("/opt/cli-backend"));
}

#[test]
fn test_forwards_filter_db_url_backend_and_config() {
    let dir = TempDir::new("fwd_test");
    write_file(
        &dir.path().join("rpcql.toml"),
        "dialect = \"postgres\"\nbackend = \"drv\"\n",
    );
    write_file(&dir.path().join("schema.sql"), "");
    write_file(&dir.path().join("rpcql/queries.rpcql"), "");

    let log = dir.path().join("args.log");
    let fake_rpcqlc = dir.path().join("fake-rpcqlc");
    write_argv_recorder(&fake_rpcqlc, &log, 0, "", "");

    let out = run_rpcql(
        dir.path(),
        &[
            "--rpcqlc",
            fake_rpcqlc.to_str().unwrap(),
            "--backend",
            "/opt/override-drv",
            "test",
            "users_suite::",
            "--db-url",
            "postgres://u:p@localhost/db",
        ],
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let args = read_recorded_args(&log);
    assert_eq!(args[0], "test");
    assert_eq!(flag_value(&args, "--dialect"), Some("postgres"));
    assert!(flag_value(&args, "--ddl").is_some_and(|v| v.ends_with("schema.sql")));
    assert_eq!(flag_value(&args, "--filter"), Some("users_suite::"));
    assert_eq!(flag_value(&args, "--db-url"), Some("postgres://u:p@localhost/db"));
    assert_eq!(flag_value(&args, "--backend"), Some("/opt/override-drv"));

    // Failing `rpcqlc test` propagates non-zero exit and message.
    write_argv_recorder(&fake_rpcqlc, &log, 1, "", "");
    let fail = run_rpcql(
        dir.path(),
        &["--rpcqlc", fake_rpcqlc.to_str().unwrap(), "test"],
    );
    assert!(!fail.status.success());
    assert!(String::from_utf8_lossy(&fail.stderr).contains("one or more tests failed"));
}

#[test]
fn explain_forwards_args_args_file_sql_only_db_url_schema_json_and_backend() {
    let dir = TempDir::new("fwd_explain");
    write_file(
        &dir.path().join("rpcql.toml"),
        "dialect = \"sqlite\"\nschema = \"cat.json\"\nbackend = \"cfg-drv\"\n",
    );
    write_file(&dir.path().join("cat.json"), "{}");
    write_file(&dir.path().join("rpcql/queries.rpcql"), "");

    let log = dir.path().join("args.log");
    let fake_rpcqlc = dir.path().join("fake-rpcqlc");
    write_argv_recorder(&fake_rpcqlc, &log, 0, "", "");

    let out = run_rpcql(
        dir.path(),
        &[
            "--rpcqlc",
            fake_rpcqlc.to_str().unwrap(),
            "explain",
            "inv::get_item",
            "--args",
            "[1,2]",
            "--sql-only",
            "--db-url",
            "sqlite::memory:",
        ],
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let args = read_recorded_args(&log);
    assert_eq!(args[0], "explain");
    assert_eq!(args[2], "inv::get_item");
    assert_eq!(flag_value(&args, "--args"), Some("[1,2]"));
    assert!(args.iter().any(|a| a == "--sql-only"));
    assert_eq!(flag_value(&args, "--db-url"), Some("sqlite::memory:"));
    assert!(flag_value(&args, "--schema-json").is_some_and(|v| v.ends_with("cat.json")));
    assert!(flag_value(&args, "--backend").is_some_and(|v| v.ends_with("cfg-drv")));

    // `--args-file` and CLI `--backend` override.
    let out2 = run_rpcql(
        dir.path(),
        &[
            "--rpcqlc",
            fake_rpcqlc.to_str().unwrap(),
            "--backend",
            "/opt/cli-drv",
            "explain",
            "inv::get_item",
            "--args-file",
            "params.json",
        ],
    );
    assert!(out2.status.success());
    let args2 = read_recorded_args(&log);
    assert_eq!(flag_value(&args2, "--args-file"), Some("params.json"));
    assert_eq!(flag_value(&args2, "--backend"), Some("/opt/cli-drv"));
    assert!(!args2.iter().any(|a| a == "--sql-only"));

    // `--args` and `--args-file` conflict.
    let conflict = run_rpcql(
        dir.path(),
        &[
            "--rpcqlc",
            fake_rpcqlc.to_str().unwrap(),
            "explain",
            "inv::get_item",
            "--args",
            "[]",
            "--args-file",
            "params.json",
        ],
    );
    assert!(!conflict.status.success());

    // Failing `rpcqlc explain` propagates non-zero exit.
    write_argv_recorder(&fake_rpcqlc, &log, 1, "", "");
    let fail = run_rpcql(
        dir.path(),
        &["--rpcqlc", fake_rpcqlc.to_str().unwrap(), "explain", "inv::get_item"],
    );
    assert!(!fail.status.success());
    assert!(String::from_utf8_lossy(&fail.stderr).contains("explain failed"));
}

#[test]
fn gen_forwards_go_import_prefix_java_kotlin_options_and_pg_flags() {
    let dir = TempDir::new("fwd_gen");
    let log = dir.path().join("args.log");
    let fake_gen = dir.path().join("fake-gen");
    // Also creates dummy `--pg-sql-out` file when requested so `sync_dir` succeeds.
    let script = format!(
        r#"#!/bin/sh
: > '{log}'
pg_out=""
prev=""
for arg in "$@"; do
    printf '%s\n' "$arg" >> '{log}'
    if [ "$prev" = "--pg-sql-out" ]; then pg_out="$arg"; fi
    prev="$arg"
done
if [ -n "$pg_out" ]; then
    printf '%s\n' '-- Generated by rpcqlc' > "$pg_out"
fi
exit 0
"#,
        log = log.display()
    );
    write_executable(&fake_gen, &script);

    // Go project with quoted module path in `go.mod`.
    let go_dir = dir.path().join("go_proj");
    write_file(&go_dir.join("go.mod"), "module \"example.com/acme/app\"\n\ngo 1.22\n");
    write_file(
        &go_dir.join("rpcql.toml"),
        "dialect = \"sqlite\"\nentry = \"queries/main_api.rpcql\"\n[codegen]\nlang = \"go\"\ndriver = \"rpcql-sqlite\"\n[codegen.go]\npackage_name = \"custompkg\"\n",
    );
    write_file(&go_dir.join("schema.sql"), "");
    write_file(&go_dir.join("queries/main_api.rpcql"), "");

    let out = run_rpcql(&go_dir, &["--rpcql-gen", fake_gen.to_str().unwrap(), "gen"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let args = read_recorded_args(&log);
    assert_eq!(flag_value(&args, "--lang"), Some("go"));
    assert_eq!(flag_value(&args, "--driver"), Some("rpcql-sqlite"));
    assert_eq!(flag_value(&args, "--module-name"), Some("main_api"));
    assert_eq!(flag_value(&args, "--package-name"), Some("custompkg"));
    assert_eq!(
        flag_value(&args, "--go-import-prefix"),
        Some("example.com/acme/app/internal/rpcql")
    );

    // Java project with client_name & package_name.
    let java_dir = dir.path().join("java_proj");
    write_file(
        &java_dir.join("rpcql.toml"),
        "dialect = \"postgres\"\n[postgres]\nversioned = false\n[codegen]\nlang = \"java\"\n[codegen.java]\nclient_name = \"MyClient\"\npackage_name = \"com.acme.db\"\n",
    );
    write_file(&java_dir.join("schema.sql"), "");
    write_file(&java_dir.join("rpcql/queries.rpcql"), "");
    let out = run_rpcql(&java_dir, &["--rpcql-gen", fake_gen.to_str().unwrap(), "gen"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let args = read_recorded_args(&log);
    assert_eq!(flag_value(&args, "--client-name"), Some("MyClient"));
    assert_eq!(flag_value(&args, "--package-name"), Some("com.acme.db"));
    assert!(flag_value(&args, "--pg-sql-out").is_some_and(|v| v.ends_with("queries.sql")));
    assert!(!args.iter().any(|a| a == "--pg-versioned"));

    // Kotlin project with postgres versioned = true and `--schema-json`.
    let kt_dir = dir.path().join("kt_proj");
    write_file(
        &kt_dir.join("rpcql.toml"),
        "dialect = \"postgres\"\nschema = \"s.json\"\n[codegen]\nlang = \"kotlin\"\n[codegen.kotlin]\nclient_name = \"KtClient\"\npackage_name = \"com.acme.kt\"\n",
    );
    write_file(&kt_dir.join("s.json"), "{}");
    write_file(&kt_dir.join("rpcql/queries.rpcql"), "");
    let out = run_rpcql(&kt_dir, &["--rpcql-gen", fake_gen.to_str().unwrap(), "gen"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let args = read_recorded_args(&log);
    assert_eq!(flag_value(&args, "--client-name"), Some("KtClient"));
    assert_eq!(flag_value(&args, "--package-name"), Some("com.acme.kt"));
    assert!(flag_value(&args, "--schema-json").is_some_and(|v| v.ends_with("s.json")));
    assert!(args.iter().any(|a| a == "--pg-versioned"));
}

// ============================================================================
// gen staging, --check, collision, and stale cleanup tests
// ============================================================================

fn write_fake_gen_emitter(script_path: &Path, files: &[(&str, &str)], pg_sql: Option<&str>) {
    let mut body = String::from(
        "#!/bin/sh\nout_dir=\"\"\npg_out=\"\"\nprev=\"\"\nfor arg in \"$@\"; do\n  if [ \"$prev\" = \"--out-dir\" ]; then out_dir=\"$arg\"; fi\n  if [ \"$prev\" = \"--pg-sql-out\" ]; then pg_out=\"$arg\"; fi\n  prev=\"$arg\"\ndone\n",
    );
    for (rel, content) in files {
        let escaped = content.replace('\'', "'\\''");
        body.push_str(&format!(
            "mkdir -p \"$(dirname \"$out_dir/{rel}\")\"\nprintf '%s' '{escaped}' > \"$out_dir/{rel}\"\n"
        ));
    }
    if let Some(sql) = pg_sql {
        let escaped = sql.replace('\'', "'\\''");
        body.push_str(&format!(
            "if [ -n \"$pg_out\" ]; then printf '%s' '{escaped}' > \"$pg_out\"; fi\n"
        ));
    }
    write_executable(script_path, &body);
}

#[test]
fn gen_check_missing_does_not_create_dir_and_detects_collision() {
    let dir = TempDir::new("gen_check_states");
    write_file(&dir.path().join("rpcql.toml"), "dialect = \"sqlite\"\n");
    write_file(&dir.path().join("schema.sql"), "");
    write_file(&dir.path().join("rpcql/queries.rpcql"), "");

    let fake_gen = dir.path().join("fake-gen");
    write_fake_gen_emitter(
        &fake_gen,
        &[("users.rs", "// @generated by rpcql-gen\npub struct U;\n")],
        None,
    );

    // Missing: exits non-zero, reports `missing:`, does NOT create `src/rpcql`.
    let out = run_rpcql(dir.path(), &["--rpcql-gen", fake_gen.to_str().unwrap(), "gen", "--check"]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("missing: src/rpcql/users.rs"), "{err}");
    assert!(!dir.path().join("src/rpcql").exists());

    // Handwritten collision during `gen --check`: exits non-zero and leaves file untouched.
    write_file(&dir.path().join("src/rpcql/users.rs"), "// handwritten\n");
    let coll = run_rpcql(dir.path(), &["--rpcql-gen", fake_gen.to_str().unwrap(), "gen", "--check"]);
    assert!(!coll.status.success());
    let err = String::from_utf8_lossy(&coll.stderr);
    assert!(err.contains("refusing to overwrite non-generated file"), "{err}");
    assert_eq!(
        fs::read_to_string(dir.path().join("src/rpcql/users.rs")).unwrap(),
        "// handwritten\n"
    );
}

#[test]
fn gen_stale_cleanup_nested_dirs_non_matching_ext_and_all_headers() {
    let dir = TempDir::new("stale_cleanup");
    write_file(&dir.path().join("rpcql.toml"), "dialect = \"postgres\"\n");
    write_file(&dir.path().join("schema.sql"), "");
    write_file(&dir.path().join("rpcql/queries.rpcql"), "");

    let fake_gen = dir.path().join("fake-gen");
    write_fake_gen_emitter(
        &fake_gen,
        &[("live.rs", "// @generated by rpcql-gen\n")],
        Some("-- Generated by rpcqlc\nSELECT 1;\n"),
    );

    // Place stale generated files using all 5 recognized headers.
    let headers = [
        "// @generated by rpcql-gen\n",
        "// @generated by rpcql.\n",
        "// Code generated by rpcql-gen\n",
        "# @generated by rpcql-gen\n",
        "# @generated by rpcql.\n",
    ];
    for (i, hdr) in headers.iter().enumerate() {
        write_file(&dir.path().join(format!("src/rpcql/stale_{i}.rs")), hdr);
    }
    // Deeply nested stale file -> parent dirs should be pruned up to `src/rpcql`.
    write_file(
        &dir.path().join("src/rpcql/deep/a/b/old.rs"),
        "// @generated by rpcql-gen\n",
    );
    // Partially empty nested dir -> `sub/` pruned, `keep/` and `keep/hand.rs` preserved.
    write_file(
        &dir.path().join("src/rpcql/keep/sub/old.rs"),
        "// @generated by rpcql-gen\n",
    );
    write_file(&dir.path().join("src/rpcql/keep/hand.rs"), "// handwritten\n");
    // Non-matching extension with generated header -> preserved.
    write_file(
        &dir.path().join("src/rpcql/notes.txt"),
        "// @generated by rpcql-gen\n",
    );
    // Stale SQL file in `rpcql/sql` -> removed; handwritten SQL -> preserved.
    write_file(
        &dir.path().join("rpcql/sql/old.sql"),
        "-- Generated by rpcqlc\n",
    );
    write_file(&dir.path().join("rpcql/sql/manual.sql"), "-- manual\n");

    let out = run_rpcql(dir.path(), &["--rpcql-gen", fake_gen.to_str().unwrap(), "gen"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));

    for i in 0..headers.len() {
        assert!(!dir.path().join(format!("src/rpcql/stale_{i}.rs")).exists());
    }
    assert!(!dir.path().join("src/rpcql/deep").exists());
    assert!(!dir.path().join("src/rpcql/keep/sub").exists());
    assert!(dir.path().join("src/rpcql/keep/hand.rs").is_file());
    assert!(dir.path().join("src/rpcql/notes.txt").is_file());
    assert!(!dir.path().join("rpcql/sql/old.sql").exists());
    assert!(dir.path().join("rpcql/sql/manual.sql").is_file());
    assert!(dir.path().join("rpcql/sql/queries.sql").is_file());
    assert!(dir.path().join("src/rpcql/live.rs").is_file());
}

#[test]
fn gen_failure_output_formatting_stdout_only_and_empty() {
    let dir = TempDir::new("gen_fail_fmt");
    write_file(&dir.path().join("rpcql.toml"), "dialect = \"sqlite\"\n");
    write_file(&dir.path().join("schema.sql"), "");
    write_file(&dir.path().join("rpcql/queries.rpcql"), "");

    let log = dir.path().join("log");
    let fake_gen = dir.path().join("fake-gen");

    write_argv_recorder(&fake_gen, &log, 1, "only on stdout", "");
    let out1 = run_rpcql(dir.path(), &["--rpcql-gen", fake_gen.to_str().unwrap(), "gen"]);
    assert!(!out1.status.success());
    assert!(String::from_utf8_lossy(&out1.stderr).contains("only on stdout"));

    write_argv_recorder(&fake_gen, &log, 2, "", "");
    let out2 = run_rpcql(dir.path(), &["--rpcql-gen", fake_gen.to_str().unwrap(), "gen"]);
    assert!(!out2.status.success());
    assert!(String::from_utf8_lossy(&out2.stderr).contains("exited with"));
}

#[test]
#[ignore = "BUG: `rpcql gen` writes earlier staged files (a_first.rs) before failing on a later handwritten collision (b_second.rs), leaving partial output"]
fn gen_atomicity_on_handwritten_collision_mid_sync() {
    let dir = TempDir::new("gen_atomic_coll");
    write_file(&dir.path().join("rpcql.toml"), "dialect = \"sqlite\"\n");
    write_file(&dir.path().join("schema.sql"), "");
    write_file(&dir.path().join("rpcql/queries.rpcql"), "");
    write_file(&dir.path().join("src/rpcql/b_second.rs"), "// handwritten\n");

    let fake_gen = dir.path().join("fake-gen");
    write_fake_gen_emitter(
        &fake_gen,
        &[
            ("a_first.rs", "// @generated by rpcql-gen\n"),
            ("b_second.rs", "// @generated by rpcql-gen\n"),
        ],
        None,
    );

    let out = run_rpcql(dir.path(), &["--rpcql-gen", fake_gen.to_str().unwrap(), "gen"]);
    assert!(!out.status.success());
    assert!(
        !dir.path().join("src/rpcql/a_first.rs").exists(),
        "expected no partial write to a_first.rs when b_second.rs collides with a handwritten file"
    );
}

// ============================================================================
// Real rpcqlc + rpcql-gen MariaDB tests
// ============================================================================

#[test]
fn check_mariadb_valid_and_multi_file_errors_with_config() {
    ensure_sibling_tools();
    let dir = TempDir::new("mariadb_check");
    let proj = dir.path().join("proj");
    let outside = dir.path().join("outside");
    fs::create_dir_all(&outside).unwrap();

    write_file(&proj.join("rpcql.toml"), "dialect = \"mariadb\"\n");
    write_file(
        &proj.join("schema.sql"),
        "CREATE TABLE users (id BIGINT PRIMARY KEY, name VARCHAR(255) NOT NULL);\n",
    );
    write_file(
        &proj.join("rpcql/users.rpcql"),
        "import schema::users;\nquery all_users() { users.map(\\(u) -> { id: u.id, name: u.name }) }\n",
    );
    write_file(&proj.join("rpcql/queries.rpcql"), "import users;\n");

    let ok = run_rpcql(&outside, &["--config", "../proj/rpcql.toml", "check"]);
    assert!(
        ok.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ok.stderr)
    );

    write_file(
        &proj.join("rpcql/bad1.rpcql"),
        "import schema::missing1;\nquery q() { missing1.map(\\(r) -> { id: r.id }) }\n",
    );
    write_file(
        &proj.join("rpcql/bad2.rpcql"),
        "import schema::missing2;\nquery q() { missing2.map(\\(r) -> { id: r.id }) }\n",
    );
    write_file(
        &proj.join("rpcql/queries.rpcql"),
        "import users;\nimport bad1;\nimport bad2;\n",
    );

    let fail = run_rpcql(&outside, &["--config", "../proj/rpcql.toml", "check"]);
    assert!(!fail.status.success());
    let err = String::from_utf8_lossy(&fail.stderr);
    assert!(err.contains("bad1.rpcql"), "{err}");
    assert!(err.contains("bad2.rpcql"), "{err}");
}
