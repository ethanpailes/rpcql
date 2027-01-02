use crate::catalog::Catalog;
use crate::dialect::{Capabilities, Dialect, DialectError, FnSig, ParamShape, SqlQuery};
use crate::ir::{CompiledModule, CompiledTestPlan, ModPlan, ModPlanKind, RelGraph};
use crate::ops::{BinOp, UnOp};
use crate::types::ScalarType;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};

/// Current JSONL backend subprocess RPC protocol version.
pub const BACKEND_PROTOCOL_VERSION: u32 = 1;

/// Outcome of a single executed `suite` test case.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestCaseOutcome {
    pub full_name: String,
    pub error: Option<String>,
}

/// Aggregated result of executing a [`CompiledTestPlan`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestSummary {
    pub passed: usize,
    pub failed: usize,
    pub outcomes: Vec<TestCaseOutcome>,
}

/// Extra compile-time artifact emitted by a backend (e.g. PostgreSQL wrapper SQL).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmittedArtifact {
    pub filename: String,
    pub content: String,
}

/// Request passed to [`Backend::explain`].
pub struct ExplainRequest<'a> {
    pub module: &'a CompiledModule,
    pub entry: &'a str,
    pub args: &'a JsonValue,
    pub sql_only: bool,
    pub db_url: Option<&'a str>,
    pub ddl_sql: Option<&'a str>,
}

/// Static scalar type descriptor returned by the `info` JSONL RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScalarTypeInfo {
    pub name: String,
    #[serde(default)]
    pub numeric: bool,
    #[serde(default)]
    pub orderable: bool,
    #[serde(default)]
    pub equatable: bool,
}

/// Named host-engine function signature returned by the `info` JSONL RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamedFnSig {
    pub name: String,
    pub sig: FnSig,
}

/// Metadata returned once by an out-of-tree backend executable's `info` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DialectInfo {
    pub protocol_version: u32,
    pub name: String,
    #[serde(default)]
    pub scalar_types: Vec<ScalarTypeInfo>,
    #[serde(default = "default_int_lit")]
    pub int_literal_type: String,
    #[serde(default = "default_float_lit")]
    pub float_literal_type: String,
    #[serde(default = "default_string_lit")]
    pub string_literal_type: String,
    #[serde(default)]
    pub avg_return_types: BTreeMap<String, String>,
    #[serde(default)]
    pub scalar_fns: Vec<NamedFnSig>,
    #[serde(default)]
    pub agg_fns: Vec<NamedFnSig>,
    #[serde(default)]
    pub capabilities: Capabilities,
}

fn default_int_lit() -> String {
    "int".to_string()
}

fn default_float_lit() -> String {
    "float64".to_string()
}

fn default_string_lit() -> String {
    "text".to_string()
}

/// Unified database backend interface implemented directly by in-tree backends and by
/// [`SubprocessBackend`] for external executable drivers speaking JSONL over stdin/stdout.
pub trait Backend: Send + Sync {
    fn name(&self) -> &str;
    fn dialect(&self) -> &dyn Dialect;

    fn emit_artifacts(
        &self,
        _module_name: &str,
        _module: &CompiledModule,
        _options: &JsonValue,
    ) -> Result<Vec<EmittedArtifact>, String> {
        Ok(Vec::new())
    }

    fn run_tests(
        &self,
        plan: &CompiledTestPlan,
        ddl_sql: &str,
        db_url: Option<&str>,
        filter: Option<&str>,
    ) -> Result<TestSummary, String>;

    fn explain(&self, req: ExplainRequest<'_>) -> Result<String, String>;
}

/// String-keyed registry of database backends.
#[derive(Default)]
pub struct BackendRegistry {
    builtins: HashMap<String, Arc<dyn Backend>>,
}

impl BackendRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, backend: Arc<dyn Backend>) {
        self.builtins.insert(backend.name().to_string(), backend);
    }

    pub fn names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self.builtins.keys().map(String::as_str).collect();
        names.sort_unstable();
        names
    }

    /// Resolves a backend by dialect name, spawning `explicit_bin` as a [`SubprocessBackend`]
    /// when provided.
    pub fn resolve(
        &self,
        dialect: &str,
        explicit_bin: Option<&Path>,
    ) -> Result<Arc<dyn Backend>, String> {
        if let Some(bin) = explicit_bin {
            return Ok(Arc::new(SubprocessBackend::spawn(dialect, bin)?));
        }
        if let Some(backend) = self.builtins.get(dialect) {
            return Ok(Arc::clone(backend));
        }
        let available = self.names().join(", ");
        Err(format!(
            "unknown dialect `{dialect}` (built-in dialects: {available}; for an external backend, set `backend = \"<path>\"` in `rpcql.toml` or pass `--backend <path>`)"
        ))
    }
}

struct ChildPipe {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    label: String,
}

impl ChildPipe {
    fn spawn(executable: &Path) -> Result<Self, String> {
        let mut child = Command::new(executable)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| {
                format!(
                    "failed to spawn backend executable `{}`: {e}",
                    executable.display()
                )
            })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "backend process missing piped stdin".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "backend process missing piped stdout".to_string())?;
        Ok(Self {
            child,
            stdin: Some(stdin),
            stdout: BufReader::new(stdout),
            next_id: 1,
            label: executable.display().to_string(),
        })
    }

    fn call<P: Serialize, R: for<'de> Deserialize<'de>>(
        &mut self,
        method: &str,
        params: &P,
    ) -> Result<R, String> {
        #[derive(Serialize)]
        struct Req<'a, P: Serialize> {
            id: u64,
            method: &'a str,
            params: &'a P,
        }
        #[derive(Deserialize)]
        struct Resp {
            id: u64,
            ok: bool,
            #[serde(default)]
            result: JsonValue,
            #[serde(default)]
            error: Option<String>,
        }

        let id = self.next_id;
        self.next_id += 1;
        let line = serde_json::to_string(&Req { id, method, params })
            .map_err(|e| format!("failed to serialize backend request `{method}`: {e}"))?;
        let stdin = self.stdin.as_mut().ok_or_else(|| {
            format!("backend `{}` stdin is closed", self.label)
        })?;
        writeln!(stdin, "{line}")
            .and_then(|()| stdin.flush())
            .map_err(|e| {
                format!(
                    "failed writing `{method}` request to backend `{}`: {e}",
                    self.label
                )
            })?;

        let mut resp_line = String::new();
        let n = self.stdout.read_line(&mut resp_line).map_err(|e| {
            format!(
                "failed reading `{method}` response from backend `{}`: {e}",
                self.label
            )
        })?;
        if n == 0 {
            let status = self
                .child
                .try_wait()
                .ok()
                .flatten()
                .map(|s| format!(" (exit {s})"))
                .unwrap_or_default();
            return Err(format!(
                "backend `{}` closed stdout unexpectedly while handling `{method}`{status}",
                self.label
            ));
        }

        let resp: Resp = serde_json::from_str(&resp_line).map_err(|e| {
            format!(
                "backend `{}` returned invalid JSON for `{method}`: {e}",
                self.label
            )
        })?;
        if resp.id != id {
            return Err(format!(
                "backend `{}` returned mismatched response id {} (expected {id}) for `{method}`",
                self.label, resp.id
            ));
        }
        if !resp.ok {
            return Err(resp
                .error
                .unwrap_or_else(|| format!("backend `{}` failed `{method}`", self.label)));
        }
        serde_json::from_value(resp.result).map_err(|e| {
            format!(
                "backend `{}` returned malformed result for `{method}`: {e}",
                self.label
            )
        })
    }
}

impl Drop for ChildPipe {
    fn drop(&mut self) {
        if let Some(mut stdin) = self.stdin.take() {
            let _ = writeln!(
                stdin,
                "{{\"id\":{},\"method\":\"shutdown\",\"params\":{{}}}}",
                self.next_id
            );
            let _ = stdin.flush();
            // Drop stdin so backends exit cleanly if reading until EOF.
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                _ => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    return;
                }
            }
        }
    }
}

struct SubprocessDialect {
    info: DialectInfo,
    scalars: HashMap<String, ScalarTypeInfo>,
    scalar_fn_map: HashMap<String, FnSig>,
    agg_fn_map: HashMap<String, FnSig>,
    can_cast_cache: Mutex<HashMap<(ScalarType, ScalarType), bool>>,
    pipe: Arc<Mutex<ChildPipe>>,
}

impl SubprocessDialect {
    fn new(info: DialectInfo, pipe: Arc<Mutex<ChildPipe>>) -> Self {
        let scalars = info
            .scalar_types
            .iter()
            .cloned()
            .map(|s| (s.name.clone(), s))
            .collect();
        let scalar_fn_map = info
            .scalar_fns
            .iter()
            .cloned()
            .map(|f| (f.name, f.sig))
            .collect();
        let agg_fn_map = info
            .agg_fns
            .iter()
            .cloned()
            .map(|f| (f.name, f.sig))
            .collect();
        Self {
            info,
            scalars,
            scalar_fn_map,
            agg_fn_map,
            can_cast_cache: Mutex::new(HashMap::new()),
            pipe,
        }
    }
}

impl Dialect for SubprocessDialect {
    fn name(&self) -> &str {
        &self.info.name
    }

    fn is_scalar(&self, name: &str) -> bool {
        self.scalars.contains_key(name)
    }

    fn capabilities(&self) -> Capabilities {
        self.info.capabilities
    }

    fn scalar_types(&self) -> Vec<&str> {
        self.info
            .scalar_types
            .iter()
            .map(|s| s.name.as_str())
            .collect()
    }

    fn is_numeric(&self, ty: &ScalarType) -> bool {
        self.scalars.get(ty.as_str()).is_some_and(|s| s.numeric)
    }

    fn is_orderable(&self, ty: &ScalarType) -> bool {
        self.scalars.get(ty.as_str()).is_some_and(|s| s.orderable)
    }

    fn is_equatable(&self, ty: &ScalarType) -> bool {
        self.scalars.get(ty.as_str()).is_some_and(|s| s.equatable)
    }

    fn can_cast(&self, from: &ScalarType, to: &ScalarType) -> bool {
        if !self.is_scalar(from.as_str()) || !self.is_scalar(to.as_str()) {
            return false;
        }
        let key = (from.clone(), to.clone());
        if let Ok(cache) = self.can_cast_cache.lock()
            && let Some(&allowed) = cache.get(&key)
        {
            return allowed;
        }
        #[derive(Serialize)]
        struct Params<'a> {
            from: &'a str,
            to: &'a str,
        }
        let allowed = match self.pipe.lock() {
            Ok(mut guard) => match guard.call::<_, bool>(
                "can_cast",
                &Params {
                    from: from.as_str(),
                    to: to.as_str(),
                },
            ) {
                Ok(allowed) => allowed,
                Err(_) => return false,
            },
            Err(_) => return false,
        };
        if let Ok(mut cache) = self.can_cast_cache.lock() {
            cache.insert(key, allowed);
        }
        allowed
    }

    fn int_literal_type(&self) -> ScalarType {
        ScalarType::new(self.info.int_literal_type.clone())
    }

    fn float_literal_type(&self) -> ScalarType {
        ScalarType::new(self.info.float_literal_type.clone())
    }

    fn string_literal_type(&self) -> ScalarType {
        ScalarType::new(self.info.string_literal_type.clone())
    }

    fn avg_return_type(&self, ty: &ScalarType) -> Option<ScalarType> {
        if let Some(mapped) = self.info.avg_return_types.get(ty.as_str()) {
            return Some(ScalarType::new(mapped.clone()));
        }
        if self.is_numeric(ty) {
            Some(self.float_literal_type())
        } else {
            None
        }
    }

    fn unop_type(&self, op: UnOp, ty: &ScalarType) -> Option<ScalarType> {
        if op == UnOp::Neg && self.is_numeric(ty) {
            Some(ty.clone())
        } else {
            None
        }
    }

    fn binop_type(&self, op: BinOp, left: &ScalarType, right: &ScalarType) -> Option<ScalarType> {
        if op.is_arithmetic() && left == right && self.is_numeric(left) {
            Some(left.clone())
        } else {
            None
        }
    }

    fn scalar_fn_sig(&self, name: &str) -> Option<FnSig> {
        self.scalar_fn_map.get(name).cloned()
    }

    fn scalar_fn_names(&self) -> Vec<&str> {
        self.info
            .scalar_fns
            .iter()
            .map(|f| f.name.as_str())
            .collect()
    }

    fn agg_fn_sig(&self, name: &str) -> Option<FnSig> {
        self.agg_fn_map.get(name).cloned()
    }

    fn load_schema_ddl(&self, ddl: &str) -> Result<Catalog, DialectError> {
        #[derive(Serialize)]
        struct Params<'a> {
            ddl: &'a str,
        }
        let mut guard = self
            .pipe
            .lock()
            .map_err(|_| DialectError("backend process mutex poisoned".to_string()))?;
        let catalog: Catalog = guard
            .call("load_ddl", &Params { ddl })
            .map_err(DialectError)?;
        if catalog.format_version != crate::FORMAT_VERSION {
            return Err(DialectError(format!(
                "backend load_ddl returned catalog format_version {}, expected {}",
                catalog.format_version,
                crate::FORMAT_VERSION
            )));
        }
        Ok(catalog)
    }

    fn lower_to_sql(
        &self,
        graph: &RelGraph,
        param_shapes: &[ParamShape],
    ) -> Result<SqlQuery, DialectError> {
        #[derive(Serialize)]
        struct Params<'a> {
            graph: &'a RelGraph,
            param_shapes: &'a [ParamShape],
        }
        let mut guard = self
            .pipe
            .lock()
            .map_err(|_| DialectError("backend process mutex poisoned".to_string()))?;
        guard
            .call("lower_query", &Params { graph, param_shapes })
            .map_err(DialectError)
    }

    fn lower_mod_to_sql(
        &self,
        plan: &ModPlan,
        param_shapes: &[ParamShape],
    ) -> Result<Option<SqlQuery>, DialectError> {
        if matches!(plan.kind, ModPlanKind::Noop) {
            return Ok(None);
        }
        #[derive(Serialize)]
        struct Params<'a> {
            plan: &'a ModPlan,
            param_shapes: &'a [ParamShape],
        }
        let mut guard = self
            .pipe
            .lock()
            .map_err(|_| DialectError("backend process mutex poisoned".to_string()))?;
        guard
            .call("lower_mod", &Params { plan, param_shapes })
            .map_err(DialectError)
    }
}

/// [`Backend`] implementation that communicates with an external executable via JSONL RPC
/// over stdin and stdout.
pub struct SubprocessBackend {
    dialect: SubprocessDialect,
    pipe: Arc<Mutex<ChildPipe>>,
}

impl SubprocessBackend {
    /// Spawns `executable` and queries its `info` RPC once to cache dialect metadata.
    pub fn spawn(expected_dialect: &str, executable: &Path) -> Result<Self, String> {
        let mut pipe = ChildPipe::spawn(executable)?;
        let info: DialectInfo = pipe.call("info", &serde_json::json!({}))?;
        if info.protocol_version != BACKEND_PROTOCOL_VERSION {
            return Err(format!(
                "backend `{}` uses protocol_version {} (expected {BACKEND_PROTOCOL_VERSION})",
                executable.display(),
                info.protocol_version
            ));
        }
        if info.name != expected_dialect {
            return Err(format!(
                "backend `{}` reported dialect `{}` (expected `{expected_dialect}`)",
                executable.display(),
                info.name
            ));
        }
        let pipe = Arc::new(Mutex::new(pipe));
        let dialect = SubprocessDialect::new(info, Arc::clone(&pipe));
        Ok(Self { dialect, pipe })
    }
}

impl Backend for SubprocessBackend {
    fn name(&self) -> &str {
        self.dialect.name()
    }

    fn dialect(&self) -> &dyn Dialect {
        &self.dialect
    }

    fn emit_artifacts(
        &self,
        module_name: &str,
        module: &CompiledModule,
        options: &JsonValue,
    ) -> Result<Vec<EmittedArtifact>, String> {
        #[derive(Serialize)]
        struct Params<'a> {
            module_name: &'a str,
            module: &'a CompiledModule,
            options: &'a JsonValue,
        }
        let mut guard = self
            .pipe
            .lock()
            .map_err(|_| "backend process mutex poisoned".to_string())?;
        guard.call(
            "emit_artifacts",
            &Params {
                module_name,
                module,
                options,
            },
        )
    }

    fn run_tests(
        &self,
        plan: &CompiledTestPlan,
        ddl_sql: &str,
        db_url: Option<&str>,
        filter: Option<&str>,
    ) -> Result<TestSummary, String> {
        #[derive(Serialize)]
        struct Params<'a> {
            plan: &'a CompiledTestPlan,
            ddl_sql: &'a str,
            db_url: Option<&'a str>,
            filter: Option<&'a str>,
        }
        let mut guard = self
            .pipe
            .lock()
            .map_err(|_| "backend process mutex poisoned".to_string())?;
        guard.call(
            "run_tests",
            &Params {
                plan,
                ddl_sql,
                db_url,
                filter,
            },
        )
    }

    fn explain(&self, req: ExplainRequest<'_>) -> Result<String, String> {
        #[derive(Serialize)]
        struct Params<'a> {
            module: &'a CompiledModule,
            entry: &'a str,
            args: &'a JsonValue,
            sql_only: bool,
            db_url: Option<&'a str>,
            ddl_sql: Option<&'a str>,
        }
        #[derive(Deserialize)]
        struct Resp {
            output: String,
        }
        let mut guard = self
            .pipe
            .lock()
            .map_err(|_| "backend process mutex poisoned".to_string())?;
        let resp: Resp = guard.call(
            "explain",
            &Params {
                module: req.module,
                entry: req.entry,
                args: req.args,
                sql_only: req.sql_only,
                db_url: req.db_url,
                ddl_sql: req.ddl_sql,
            },
        )?;
        Ok(resp.output)
    }
}
