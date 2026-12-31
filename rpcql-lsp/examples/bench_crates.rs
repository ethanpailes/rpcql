//! Benchmarks for `rpcql-lsp` (LSP request latency and re-analysis), `rpcql-compiler` phases,
//! and offline DDL loading across `sqlite`, `postgres`, and `mysql`.
//!
//! `rpcql-gen` is not a dependency of `rpcql-lsp` (and `benchmarks/record.sh` builds only
//! `rpcql-lsp --example bench_crates`), so CLI codegen is omitted here rather than invoking
//! `cargo` or relying on an unbuilt binary.

#[path = "../../benchmarks/harness.rs"]
mod harness;

use lsp_types::{
    CompletionResponse, DocumentSymbolResponse, GotoDefinitionResponse, Position, Range,
    SemanticTokensResult, Uri,
};
use rpcql_compiler::{
    MemoryModuleLoader, analysis, analyze_with_loader, checker, compile_with_loader, lexer, loader,
    parser, pretty,
};
use rpcql_core::{Catalog, Dialect, LineIndex};
use rpcql_lsp::features;
use rpcql_lsp::state::WorldState;
use rpcql_lsp::util::path_to_uri;
use rpcql_mysql::MysqlDialect;
use rpcql_pg::PgDialect;
use rpcql_sqlite::SqliteDialect;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy)]
struct Scale {
    name: &'static str,
    domains: usize,
    extra_ops: usize,
    noise_files: usize,
    edit_open_domains: usize,
}

const SCALES: [Scale; 3] = [
    Scale {
        name: "small",
        domains: 2,
        extra_ops: 0,
        noise_files: 1,
        edit_open_domains: 1,
    },
    Scale {
        name: "medium",
        domains: 8,
        extra_ops: 3,
        noise_files: 2,
        edit_open_domains: 4,
    },
    Scale {
        name: "large",
        domains: 24,
        extra_ops: 10,
        noise_files: 4,
        edit_open_domains: 8,
    },
];

const CORE_TABLES: usize = 5;
const TABLES_PER_DOMAIN: usize = 3;

#[derive(Clone, Copy)]
enum DdlKind {
    Sqlite,
    Postgres,
    Mysql,
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("rpcql_bench_crates_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create benchmark temp dir");
        Self { path }
    }

    fn write(&self, rel: &str, content: &str) -> PathBuf {
        let full = self.path.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).expect("create parent dir");
        }
        fs::write(&full, content).expect("write benchmark fixture");
        full
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct GeneratedProject {
    scale: Scale,
    schema_sql: String,
    common_src: String,
    queries_src: String,
    domains: Vec<(String, String)>,
    noise: Vec<(String, String)>,
    total_lines: usize,
    total_bytes: usize,
    domain0_lines: usize,
    domain0_bytes: usize,
    clamp_limit_domains: usize,
}

impl GeneratedProject {
    fn table_count(&self) -> usize {
        CORE_TABLES + self.scale.domains * TABLES_PER_DOMAIN
    }

    fn file_count(&self) -> usize {
        2 + self.domains.len() + self.noise.len()
    }

    fn domain0_src(&self) -> &str {
        &self.domains[0].1
    }

    fn build_memory_loader(&self) -> MemoryModuleLoader {
        let mut mem = MemoryModuleLoader::new();
        mem.insert(vec!["common".to_string()], self.common_src.clone());
        for (name, src) in &self.domains {
            mem.insert(vec![name.clone()], src.clone());
        }
        for (name, src) in &self.noise {
            mem.insert(vec!["sub".to_string(), name.clone()], src.clone());
        }
        mem
    }

    fn project_notes(&self) -> String {
        format!(
            "{} files, {} tables, {} lines, {} bytes",
            self.file_count(),
            self.table_count(),
            self.total_lines,
            self.total_bytes
        )
    }

    fn domain0_notes(&self) -> String {
        format!(
            "domain_0: {} lines, {} bytes",
            self.domain0_lines, self.domain0_bytes
        )
    }
}

struct DiskProject {
    _dir: TempDir,
    schema_uri: Uri,
    common_uri: Uri,
    queries_uri: Uri,
    domain_uris: Vec<Uri>,
    noise_uris: Vec<Uri>,
}

impl DiskProject {
    fn materialize(proj: &GeneratedProject) -> Self {
        let dir = TempDir::new(proj.scale.name);
        dir.write(
            "rpcql.toml",
            "dialect = \"sqlite\"\nschema = \"schema.sql\"\nentry = \"rpcql/queries.rpcql\"\n",
        );
        let schema_path = dir.write("schema.sql", &proj.schema_sql);
        let common_path = dir.write("rpcql/common.rpcql", &proj.common_src);
        let queries_path = dir.write("rpcql/queries.rpcql", &proj.queries_src);
        let domain_uris = proj
            .domains
            .iter()
            .map(|(name, src)| uri_for(&dir.write(&format!("rpcql/{name}.rpcql"), src)))
            .collect();
        let noise_uris = proj
            .noise
            .iter()
            .map(|(name, src)| uri_for(&dir.write(&format!("rpcql/sub/{name}.rpcql"), src)))
            .collect();
        Self {
            _dir: dir,
            schema_uri: uri_for(&schema_path),
            common_uri: uri_for(&common_path),
            queries_uri: uri_for(&queries_path),
            domain_uris,
            noise_uris,
        }
    }

    fn open_subset(&self, proj: &GeneratedProject, domain_count: usize) -> WorldState {
        let mut state = WorldState::new();
        assert_clean(state.open_doc(self.common_uri.clone(), 1, proj.common_src.clone()));
        for i in 0..domain_count {
            assert_clean(state.open_doc(
                self.domain_uris[i].clone(),
                1,
                proj.domains[i].1.clone(),
            ));
        }
        assert_clean(state.open_doc(self.queries_uri.clone(), 1, proj.queries_src.clone()));
        state
    }

    fn open_all(&self, proj: &GeneratedProject) -> WorldState {
        let mut state = self.open_subset(proj, proj.domains.len());
        for (uri, (_, src)) in self.noise_uris.iter().zip(&proj.noise) {
            assert_clean(state.open_doc(uri.clone(), 1, src.clone()));
        }
        state
    }
}

fn uri_for(path: &Path) -> Uri {
    path_to_uri(path).unwrap_or_else(|| panic!("invalid file URI for {}", path.display()))
}

fn assert_clean(updates: Vec<(Uri, Vec<lsp_types::Diagnostic>)>) {
    for (uri, diags) in updates {
        assert!(
            diags.is_empty(),
            "unexpected diagnostics in {}: {diags:#?}",
            uri.as_str()
        );
    }
}

fn pos_of(src: &str, needle: &str, offset_in_needle: usize) -> Position {
    let byte = src
        .find(needle)
        .unwrap_or_else(|| panic!("needle `{needle}` not found"))
        + offset_in_needle;
    let idx = LineIndex::new(src);
    let (line, col) = idx.line_col_utf16(src, byte);
    Position::new(line, col)
}

fn full_range(src: &str) -> Range {
    let idx = LineIndex::new(src);
    let (line, col) = idx.line_col_utf16(src, src.len());
    Range::new(Position::new(0, 0), Position::new(line, col))
}

fn generate_ddl(kind: DdlKind, domains: usize) -> String {
    let mut out = String::with_capacity(4096 + domains * 1800);
    match kind {
        DdlKind::Sqlite => {
            out.push_str(
                "-- Synthetic car-dealership schema (SQLite)\n\
PRAGMA foreign_keys = ON;\n\n\
CREATE TABLE locations (\n\
    id INTEGER PRIMARY KEY,\n\
    name TEXT NOT NULL,\n\
    city TEXT NOT NULL,\n\
    state TEXT NOT NULL,\n\
    phone TEXT NOT NULL\n\
);\n\n\
CREATE TABLE makes (\n\
    id INTEGER PRIMARY KEY,\n\
    name TEXT NOT NULL UNIQUE,\n\
    country TEXT NOT NULL\n\
);\n\n\
CREATE TABLE models (\n\
    id INTEGER PRIMARY KEY,\n\
    make_id INTEGER NOT NULL REFERENCES makes(id),\n\
    name TEXT NOT NULL,\n\
    body_style TEXT NOT NULL,\n\
    UNIQUE (make_id, name)\n\
);\n\n\
CREATE TABLE salespeople (\n\
    id INTEGER PRIMARY KEY,\n\
    location_id INTEGER NOT NULL REFERENCES locations(id),\n\
    full_name TEXT NOT NULL,\n\
    email TEXT NOT NULL UNIQUE,\n\
    active BOOLEAN NOT NULL DEFAULT TRUE\n\
);\n\n\
CREATE TABLE customers (\n\
    id TEXT PRIMARY KEY,\n\
    full_name TEXT NOT NULL,\n\
    email TEXT NOT NULL UNIQUE,\n\
    phone TEXT\n\
);\n",
            );
            for i in 0..domains {
                let _ = write!(
                    out,
                    "\n\
CREATE TABLE vehicles_{i} (\n\
    id TEXT PRIMARY KEY,\n\
    vin TEXT NOT NULL UNIQUE,\n\
    model_id INTEGER NOT NULL REFERENCES models(id),\n\
    location_id INTEGER NOT NULL REFERENCES locations(id),\n\
    year INTEGER NOT NULL,\n\
    color TEXT NOT NULL,\n\
    mileage INTEGER NOT NULL,\n\
    price_cents INTEGER NOT NULL,\n\
    condition TEXT NOT NULL CHECK (condition IN ('new', 'used', 'certified')),\n\
    fuel TEXT NOT NULL CHECK (fuel IN ('gasoline', 'hybrid', 'electric', 'diesel')),\n\
    status TEXT NOT NULL DEFAULT 'available'\n\
        CHECK (status IN ('available', 'reserved', 'sold', 'in_service')),\n\
    featured BOOLEAN NOT NULL DEFAULT FALSE,\n\
    notes TEXT,\n\
    listed_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))\n\
);\n\n\
CREATE TABLE drives_{i} (\n\
    id TEXT PRIMARY KEY,\n\
    vehicle_id TEXT NOT NULL REFERENCES vehicles_{i}(id),\n\
    customer_id TEXT NOT NULL REFERENCES customers(id),\n\
    salesperson_id INTEGER REFERENCES salespeople(id),\n\
    scheduled_for TEXT NOT NULL,\n\
    status TEXT NOT NULL DEFAULT 'scheduled'\n\
        CHECK (status IN ('scheduled', 'completed', 'cancelled'))\n\
);\n\n\
CREATE TABLE sales_{i} (\n\
    id TEXT PRIMARY KEY,\n\
    vehicle_id TEXT NOT NULL UNIQUE REFERENCES vehicles_{i}(id),\n\
    customer_id TEXT NOT NULL REFERENCES customers(id),\n\
    salesperson_id INTEGER NOT NULL REFERENCES salespeople(id),\n\
    sale_price_cents INTEGER NOT NULL,\n\
    sold_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))\n\
);\n"
                );
            }
        }
        DdlKind::Postgres => {
            out.push_str(
                "-- Synthetic car-dealership schema (PostgreSQL)\n\
CREATE TYPE vehicle_condition AS ENUM ('new', 'used', 'certified');\n\
CREATE TYPE vehicle_status AS ENUM ('available', 'reserved', 'sold', 'in_service');\n\
CREATE TYPE fuel_type AS ENUM ('gasoline', 'hybrid', 'electric', 'diesel');\n\
CREATE TYPE drive_status AS ENUM ('scheduled', 'completed', 'cancelled');\n\n\
CREATE TABLE locations (\n\
    id BIGINT PRIMARY KEY,\n\
    name TEXT NOT NULL,\n\
    city TEXT NOT NULL,\n\
    state TEXT NOT NULL,\n\
    phone TEXT NOT NULL\n\
);\n\n\
CREATE TABLE makes (\n\
    id BIGINT PRIMARY KEY,\n\
    name TEXT NOT NULL UNIQUE,\n\
    country TEXT NOT NULL\n\
);\n\n\
CREATE TABLE models (\n\
    id BIGINT PRIMARY KEY,\n\
    make_id BIGINT NOT NULL REFERENCES makes(id),\n\
    name TEXT NOT NULL,\n\
    body_style TEXT NOT NULL,\n\
    UNIQUE (make_id, name)\n\
);\n\n\
CREATE TABLE salespeople (\n\
    id BIGINT PRIMARY KEY,\n\
    location_id BIGINT NOT NULL REFERENCES locations(id),\n\
    full_name TEXT NOT NULL,\n\
    email TEXT NOT NULL UNIQUE,\n\
    active BOOLEAN NOT NULL DEFAULT TRUE\n\
);\n\n\
CREATE TABLE customers (\n\
    id UUID PRIMARY KEY,\n\
    full_name TEXT NOT NULL,\n\
    email TEXT NOT NULL UNIQUE,\n\
    phone TEXT\n\
);\n",
            );
            for i in 0..domains {
                let _ = write!(
                    out,
                    "\n\
CREATE TABLE vehicles_{i} (\n\
    id UUID PRIMARY KEY,\n\
    vin TEXT NOT NULL UNIQUE,\n\
    model_id BIGINT NOT NULL REFERENCES models(id),\n\
    location_id BIGINT NOT NULL REFERENCES locations(id),\n\
    year INTEGER NOT NULL,\n\
    color TEXT NOT NULL,\n\
    mileage BIGINT NOT NULL,\n\
    price_cents BIGINT NOT NULL,\n\
    condition vehicle_condition NOT NULL,\n\
    fuel fuel_type NOT NULL,\n\
    status vehicle_status NOT NULL DEFAULT 'available',\n\
    featured BOOLEAN NOT NULL DEFAULT FALSE,\n\
    notes TEXT,\n\
    listed_at TIMESTAMPTZ NOT NULL DEFAULT NOW()\n\
);\n\n\
CREATE TABLE drives_{i} (\n\
    id UUID PRIMARY KEY,\n\
    vehicle_id UUID NOT NULL REFERENCES vehicles_{i}(id),\n\
    customer_id UUID NOT NULL REFERENCES customers(id),\n\
    salesperson_id BIGINT REFERENCES salespeople(id),\n\
    scheduled_for TIMESTAMPTZ NOT NULL,\n\
    status drive_status NOT NULL DEFAULT 'scheduled'\n\
);\n\n\
CREATE TABLE sales_{i} (\n\
    id UUID PRIMARY KEY,\n\
    vehicle_id UUID NOT NULL UNIQUE REFERENCES vehicles_{i}(id),\n\
    customer_id UUID NOT NULL REFERENCES customers(id),\n\
    salesperson_id BIGINT NOT NULL REFERENCES salespeople(id),\n\
    sale_price_cents BIGINT NOT NULL,\n\
    sold_at TIMESTAMPTZ NOT NULL DEFAULT NOW()\n\
);\n"
                );
            }
        }
        DdlKind::Mysql => {
            out.push_str(
                "-- Synthetic car-dealership schema (MySQL)\n\
CREATE TABLE locations (\n\
    id BIGINT PRIMARY KEY,\n\
    name VARCHAR(255) NOT NULL,\n\
    city VARCHAR(255) NOT NULL,\n\
    state VARCHAR(64) NOT NULL,\n\
    phone VARCHAR(64) NOT NULL\n\
);\n\n\
CREATE TABLE makes (\n\
    id BIGINT PRIMARY KEY,\n\
    name VARCHAR(255) NOT NULL UNIQUE,\n\
    country VARCHAR(255) NOT NULL\n\
);\n\n\
CREATE TABLE models (\n\
    id BIGINT PRIMARY KEY,\n\
    make_id BIGINT NOT NULL REFERENCES makes(id),\n\
    name VARCHAR(255) NOT NULL,\n\
    body_style VARCHAR(64) NOT NULL,\n\
    UNIQUE (make_id, name)\n\
);\n\n\
CREATE TABLE salespeople (\n\
    id BIGINT PRIMARY KEY,\n\
    location_id BIGINT NOT NULL REFERENCES locations(id),\n\
    full_name VARCHAR(255) NOT NULL,\n\
    email VARCHAR(255) NOT NULL UNIQUE,\n\
    active BOOLEAN NOT NULL DEFAULT TRUE\n\
);\n\n\
CREATE TABLE customers (\n\
    id VARCHAR(36) PRIMARY KEY,\n\
    full_name VARCHAR(255) NOT NULL,\n\
    email VARCHAR(255) NOT NULL UNIQUE,\n\
    phone VARCHAR(64)\n\
);\n",
            );
            for i in 0..domains {
                let _ = write!(
                    out,
                    "\n\
CREATE TABLE vehicles_{i} (\n\
    id VARCHAR(36) PRIMARY KEY,\n\
    vin VARCHAR(32) NOT NULL UNIQUE,\n\
    model_id BIGINT NOT NULL REFERENCES models(id),\n\
    location_id BIGINT NOT NULL REFERENCES locations(id),\n\
    year BIGINT NOT NULL,\n\
    color VARCHAR(128) NOT NULL,\n\
    mileage BIGINT NOT NULL,\n\
    price_cents BIGINT NOT NULL,\n\
    `condition` VARCHAR(32) NOT NULL CHECK (`condition` IN ('new', 'used', 'certified')),\n\
    fuel VARCHAR(32) NOT NULL CHECK (fuel IN ('gasoline', 'hybrid', 'electric', 'diesel')),\n\
    status VARCHAR(32) NOT NULL DEFAULT 'available'\n\
        CHECK (status IN ('available', 'reserved', 'sold', 'in_service')),\n\
    featured BOOLEAN NOT NULL DEFAULT FALSE,\n\
    notes TEXT,\n\
    listed_at VARCHAR(32) NOT NULL DEFAULT (DATE_FORMAT(UTC_TIMESTAMP(), '%Y-%m-%dT%H:%i:%sZ'))\n\
);\n\n\
CREATE TABLE drives_{i} (\n\
    id VARCHAR(36) PRIMARY KEY,\n\
    vehicle_id VARCHAR(36) NOT NULL REFERENCES vehicles_{i}(id),\n\
    customer_id VARCHAR(36) NOT NULL REFERENCES customers(id),\n\
    salesperson_id BIGINT REFERENCES salespeople(id),\n\
    scheduled_for VARCHAR(64) NOT NULL,\n\
    status VARCHAR(32) NOT NULL DEFAULT 'scheduled'\n\
        CHECK (status IN ('scheduled', 'completed', 'cancelled'))\n\
);\n\n\
CREATE TABLE sales_{i} (\n\
    id VARCHAR(36) PRIMARY KEY,\n\
    vehicle_id VARCHAR(36) NOT NULL UNIQUE REFERENCES vehicles_{i}(id),\n\
    customer_id VARCHAR(36) NOT NULL REFERENCES customers(id),\n\
    salesperson_id BIGINT NOT NULL REFERENCES salespeople(id),\n\
    sale_price_cents BIGINT NOT NULL,\n\
    sold_at VARCHAR(32) NOT NULL DEFAULT (DATE_FORMAT(UTC_TIMESTAMP(), '%Y-%m-%dT%H:%i:%sZ'))\n\
);\n"
                );
            }
        }
    }
    out
}

fn generate_common() -> String {
    "\
// Shared types and helpers imported across dealership domain modules.
import schema::locations;

/// Ordering options for inventory search pages.
enum SortOrder {
    /// Featured vehicles first, then newest year, then lowest price.
    FeaturedFirst,
    /// Lowest price first.
    PriceAsc,
    /// Highest price first.
    PriceDesc,
    /// Newest model year first, then lowest mileage.
    YearDesc,
    /// Lowest mileage first.
    MileageAsc,
}

/// Optional patch field distinguishing unchanged from an explicit update.
enum Patch<T> {
    Keep,
    Set(T),
}

/// Standard pagination parameters.
struct PageOpts {
    limit: Maybe<int>,
    offset: int,
}

/// Clamps a requested page size to a safe upper bound.
fn clamp_limit(raw: int, cap: int) -> int {
    let shared_tag = 1;
    if raw > cap {
        cap + shared_tag - 1
    } else {
        raw
    }
}

/// Applies offset and optional clamped limit to a relation.
fn paginate<R>(relation: rel R, limit: Maybe<int>, offset: int) -> rel R {
    var out = relation.offset(offset);
    if let n = limit {
        out = out.limit(clamp_limit(n, 200));
    }
    out
}

/// Returns locations optionally filtered by state code.
fn active_locations(state_filter: Maybe<text>) {
    var locs = locations;
    if let st = state_filter {
        locs = locs.filter(\\row -> row.state == st);
    }
    locs
}
"
    .to_string()
}

fn generate_domain(i: usize, extra_ops: usize) -> String {
    let uses_clamp = i % 2 == 0;
    let mut out = String::with_capacity(8192 + extra_ops * 1400);
    let _ = writeln!(out, "// Generated dealership domain module {i}.");
    out.push_str(
        "import common::PageOpts as DomainPageOpts;\n\
import common::Patch;\n\
import common::SortOrder;\n\
import common::paginate;\n",
    );
    if uses_clamp {
        out.push_str("import common::clamp_limit;\n");
    }
    let _ = write!(
        out,
        "import schema::customers;\n\
import schema::drives_{i};\n\
import schema::locations;\n\
import schema::makes;\n\
import schema::models;\n\
import schema::sales_{i};\n\
import schema::salespeople;\n\
import schema::vehicles_{i};\n\n\
/// Filter and pagination parameters for `search_{i}`.\n\
struct Filter{i} {{\n\
    makes: List<text>,\n\
    body_styles: List<text>,\n\
    conditions: List<text>,\n\
    fuel_types: List<text>,\n\
    location_id: Maybe<int>,\n\
    min_year: Maybe<int>,\n\
    max_year: Maybe<int>,\n\
    min_price_cents: Maybe<int>,\n\
    max_price_cents: Maybe<int>,\n\
    max_mileage: Maybe<int>,\n\
    include_unavailable: bool,\n\
    sort: SortOrder,\n\
    limit: Maybe<int>,\n\
    offset: int,\n\
}}\n\n\
/// Composite overview returned by `overview_{i}`.\n\
struct Overview{i} {{\n\
    makes: rel {{\n\
        make: text,\n\
        vehicle_count: int,\n\
        min_price_cents: Maybe<int>,\n\
        max_price_cents: Maybe<int>,\n\
    }},\n\
    body_styles: rel {{\n\
        body_style: text,\n\
        vehicle_count: int,\n\
    }},\n\
    featured_pick: First<{{\n\
        id: text,\n\
        year: int,\n\
        make: text,\n\
        model: text,\n\
        price_cents: int,\n\
    }}>,\n\
}}\n\n\
/// Partial update payload for `update_{i}`.\n\
struct VehiclePatch{i} {{\n\
    price_cents: Patch<int>,\n\
    mileage: Patch<int>,\n\
    featured: Patch<bool>,\n\
    notes: Patch<Maybe<text>>,\n\
}}\n\n\
/// Filters available vehicles by optional location and maximum price.\n\
fn available_{i}(location_id: Maybe<int>, max_price_cents: Maybe<int>) {{\n\
    var available = vehicles_{i}.filter(\\row -> row.status == \"available\");\n\
    if let loc_id = location_id {{\n\
        available = available.filter(\\row -> row.location_id == loc_id);\n\
    }}\n\
    if let cap_price = max_price_cents {{\n\
        available = available.filter(\\row -> row.price_cents <= cap_price);\n\
    }}\n\
    available\n\
}}\n\n\
fn make_counts_{i}(location_id: Maybe<int>) {{\n\
    available_{i}(location_id, unknown)\n\
        .inner_join(\n\
            models,\n\
            \\(veh, model) -> veh.model_id == model.id,\n\
            \\(veh, model) -> {{ make_id: model.make_id, price_cents: veh.price_cents }},\n\
        )\n\
        .inner_join(\n\
            makes,\n\
            \\(row, make) -> row.make_id == make.id,\n\
            \\(row, make) -> {{ make: make.name, price_cents: row.price_cents }},\n\
        )\n\
        .group_by(:make, \\row -> {{\n\
            make: row.make,\n\
            vehicle_count: count(),\n\
            min_price_cents: min(row.price_cents),\n\
            max_price_cents: max(row.price_cents),\n\
        }})\n\
        .sort(:make asc)\n\
}}\n\n\
fn body_counts_{i}(location_id: Maybe<int>) {{\n\
    available_{i}(location_id, unknown)\n\
        .inner_join(\n\
            models,\n\
            \\(veh, model) -> veh.model_id == model.id,\n\
            \\(_veh, model) -> {{ body_style: model.body_style }},\n\
        )\n\
        .group_by(:body_style, \\row -> {{\n\
            body_style: row.body_style,\n\
            vehicle_count: count(),\n\
        }})\n\
        .sort(:vehicle_count desc, :body_style asc)\n\
}}\n\n\
/// Searches vehicles in domain {i} with optional filters, sorting, and pagination.\n\
query search_{i}(filter: Filter{i}) {{\n\
    let edit_tag = 1;\n\
    var filtered_vehicles = vehicles_{i};\n\
    if !filter.include_unavailable {{\n\
        filtered_vehicles = filtered_vehicles.filter(\\row -> row.status == \"available\");\n\
    }}\n\
    if !is_empty(filter.conditions) {{\n\
        filtered_vehicles = filtered_vehicles.filter(\\row -> row.condition in filter.conditions);\n\
    }}\n\
    if !is_empty(filter.fuel_types) {{\n\
        filtered_vehicles = filtered_vehicles.filter(\\row -> row.fuel in filter.fuel_types);\n\
    }}\n\
    if let loc_id = filter.location_id {{\n\
        filtered_vehicles = filtered_vehicles.filter(\\row -> row.location_id == loc_id);\n\
    }}\n\
    if let min_year = filter.min_year {{\n\
        filtered_vehicles = filtered_vehicles.filter(\\row -> row.year >= min_year);\n\
    }}\n\
    if let max_year = filter.max_year {{\n\
        filtered_vehicles = filtered_vehicles.filter(\\row -> row.year <= max_year);\n\
    }}\n\
    if let min_price = filter.min_price_cents {{\n\
        filtered_vehicles = filtered_vehicles.filter(\\row -> row.price_cents >= min_price);\n\
    }}\n\
    if let max_price = filter.max_price_cents {{\n\
        filtered_vehicles = filtered_vehicles.filter(\\row -> row.price_cents <= max_price);\n\
    }}\n\
    if let max_mileage = filter.max_mileage {{\n\
        filtered_vehicles = filtered_vehicles.filter(\\row -> row.mileage <= max_mileage);\n\
    }}\n\
    var filtered_models = models;\n\
    if !is_empty(filter.body_styles) {{\n\
        filtered_models = filtered_models.filter(\\row -> row.body_style in filter.body_styles);\n\
    }}\n\
    var filtered_makes = makes;\n\
    if !is_empty(filter.makes) {{\n\
        filtered_makes = filtered_makes.filter(\\row -> row.name in filter.makes);\n\
    }}\n\
    let with_model = filtered_vehicles.inner_join(\n\
        filtered_models,\n\
        \\(veh, model) -> veh.model_id == model.id,\n\
        \\(veh, model) -> {{\n\
            id: veh.id,\n\
            vin: veh.vin,\n\
            year: veh.year,\n\
            color: veh.color,\n\
            mileage: veh.mileage,\n\
            price_cents: veh.price_cents,\n\
            condition: veh.condition,\n\
            fuel: veh.fuel,\n\
            status: veh.status,\n\
            featured: veh.featured,\n\
            location_id: veh.location_id,\n\
            make_id: model.make_id,\n\
            model_name: model.name,\n\
            body_style: model.body_style,\n\
        }},\n\
    );\n\
    let with_make = with_model.inner_join(\n\
        filtered_makes,\n\
        \\(row, make) -> row.make_id == make.id,\n\
        \\(row, make) -> {{\n\
            id: row.id,\n\
            vin: row.vin,\n\
            year: row.year,\n\
            color: row.color,\n\
            mileage: row.mileage,\n\
            price_cents: row.price_cents,\n\
            condition: row.condition,\n\
            fuel: row.fuel,\n\
            status: row.status,\n\
            featured: row.featured,\n\
            location_id: row.location_id,\n\
            make_name: make.name,\n\
            model_name: row.model_name,\n\
            body_style: row.body_style,\n\
        }},\n\
    );\n\
    let catalog = with_make.inner_join(\n\
        locations,\n\
        \\(row, loc) -> row.location_id == loc.id,\n\
        \\(row, loc) -> {{\n\
            id: row.id,\n\
            vin: row.vin,\n\
            year: row.year,\n\
            make: row.make_name,\n\
            model: row.model_name,\n\
            body_style: row.body_style,\n\
            color: row.color,\n\
            mileage: row.mileage,\n\
            price_cents: row.price_cents,\n\
            condition: row.condition,\n\
            fuel: row.fuel,\n\
            status: row.status,\n\
            featured: row.featured,\n\
            location_name: loc.name,\n\
            location_city: loc.city,\n\
        }},\n\
    );\n\
    let sorted = match filter.sort {{\n\
        SortOrder::FeaturedFirst => catalog.sort(:featured desc, :year desc, :price_cents asc),\n\
        SortOrder::PriceAsc => catalog.sort(:price_cents asc, :year desc),\n\
        SortOrder::PriceDesc => catalog.sort(:price_cents desc, :year desc),\n\
        SortOrder::YearDesc => catalog.sort(:year desc, :mileage asc),\n\
        SortOrder::MileageAsc => catalog.sort(:mileage asc, :price_cents asc),\n\
    }};\n\
    let eff_offset = filter.offset + edit_tag - 1;\n\
    paginate(sorted, filter.limit, eff_offset).map(\\row -> {{\n\
        id: row.id,\n\
        vin: row.vin,\n\
        year: row.year,\n\
        make: row.make,\n\
        model: row.model,\n\
        body_style: row.body_style,\n\
        color: row.color,\n\
        mileage: row.mileage,\n\
        price_cents: row.price_cents,\n\
        condition: row.condition,\n\
        fuel: row.fuel,\n\
        status: row.status,\n\
        featured: row.featured,\n\
        location_name: row.location_name,\n\
        location_city: row.location_city,\n\
    }})\n\
}}\n\n\
/// Loads details for a single vehicle in domain {i}.\n\
query get_{i}(vehicle_id: text) {{\n\
    vehicles_{i}\n\
        .filter(\\row -> row.id == vehicle_id)\n\
        .inner_join(\n\
            models,\n\
            \\(veh, model) -> veh.model_id == model.id,\n\
            \\(veh, model) -> {{\n\
                id: veh.id,\n\
                vin: veh.vin,\n\
                year: veh.year,\n\
                price_cents: veh.price_cents,\n\
                location_id: veh.location_id,\n\
                make_id: model.make_id,\n\
                model_name: model.name,\n\
            }},\n\
        )\n\
        .inner_join(\n\
            makes,\n\
            \\(row, make) -> row.make_id == make.id,\n\
            \\(row, make) -> {{\n\
                id: row.id,\n\
                vin: row.vin,\n\
                year: row.year,\n\
                price_cents: row.price_cents,\n\
                location_id: row.location_id,\n\
                make_name: make.name,\n\
                model_name: row.model_name,\n\
            }},\n\
        )\n\
        .inner_join(\n\
            locations,\n\
            \\(row, loc) -> row.location_id == loc.id,\n\
            \\(row, loc) -> {{\n\
                id: row.id,\n\
                vin: row.vin,\n\
                year: row.year,\n\
                make: row.make_name,\n\
                model: row.model_name,\n\
                price_cents: row.price_cents,\n\
                location_name: loc.name,\n\
            }},\n\
        )\n\
        .first()\n\
}}\n\n\
/// Returns a composite catalog overview for domain {i}.\n\
query overview_{i}(location_id: Maybe<int>) -> Overview{i} {{\n\
    let featured = available_{i}(location_id, unknown)\n\
        .filter(\\row -> row.featured)\n\
        .inner_join(\n\
            models,\n\
            \\(veh, model) -> veh.model_id == model.id,\n\
            \\(veh, model) -> {{\n\
                id: veh.id,\n\
                year: veh.year,\n\
                price_cents: veh.price_cents,\n\
                make_id: model.make_id,\n\
                model_name: model.name,\n\
            }},\n\
        )\n\
        .inner_join(\n\
            makes,\n\
            \\(row, make) -> row.make_id == make.id,\n\
            \\(row, make) -> {{\n\
                id: row.id,\n\
                year: row.year,\n\
                make: make.name,\n\
                model: row.model_name,\n\
                price_cents: row.price_cents,\n\
            }},\n\
        )\n\
        .sort(:price_cents asc, :year desc)\n\
        .first();\n\
    Overview{i} {{\n\
        makes: make_counts_{i}(location_id),\n\
        body_styles: body_counts_{i}(location_id),\n\
        featured_pick: featured,\n\
    }}\n\
}}\n\n\
/// Ranks available vehicles within each make using window functions.\n\
query ranked_{i}(location_id: Maybe<int>) {{\n\
    available_{i}(location_id, unknown)\n\
        .inner_join(\n\
            models,\n\
            \\(veh, model) -> veh.model_id == model.id,\n\
            \\(veh, model) -> {{\n\
                id: veh.id,\n\
                year: veh.year,\n\
                price_cents: veh.price_cents,\n\
                make_id: model.make_id,\n\
                model_name: model.name,\n\
            }},\n\
        )\n\
        .inner_join(\n\
            makes,\n\
            \\(row, make) -> row.make_id == make.id,\n\
            \\(row, make) -> {{\n\
                id: row.id,\n\
                make: make.name,\n\
                model: row.model_name,\n\
                year: row.year,\n\
                price_cents: row.price_cents,\n\
            }},\n\
        )\n\
        .window(\n\
            partition(:make),\n\
            sort(:price_cents asc, :year desc),\n\
            \\row -> row {{\n\
                rank_in_make: row_number(),\n\
                prev_price_cents: lag(row.price_cents, 1),\n\
            }},\n\
        )\n\
        .window(\n\
            partition(:make),\n\
            sort(:price_cents asc, :year desc),\n\
            rows(..=@),\n\
            \\row -> {{\n\
                id: row.id,\n\
                make: row.make,\n\
                model: row.model,\n\
                year: row.year,\n\
                price_cents: row.price_cents,\n\
                rank_in_make: row.rank_in_make,\n\
                running_total_cents: sum(row.price_cents),\n\
                prev_price_cents: row.prev_price_cents,\n\
            }},\n\
        )\n\
        .sort(:make asc, :rank_in_make asc)\n\
}}\n\n\
/// Returns recent completed sales in domain {i}.\n\
query recent_sales_{i}(page: DomainPageOpts, cap: int) {{\n"
    );
    if uses_clamp {
        out.push_str("    let eff_cap = clamp_limit(cap, 100);\n");
    } else {
        out.push_str("    let eff_cap = if cap > 100 { 100 } else { cap };\n");
    }
    let _ = write!(
        out,
        "    let joined = sales_{i}\n\
        .inner_join(\n\
            vehicles_{i},\n\
            \\(sale, veh) -> sale.vehicle_id == veh.id,\n\
            \\(sale, veh) -> {{\n\
                sale_id: sale.id,\n\
                sale_price_cents: sale.sale_price_cents,\n\
                sold_at: sale.sold_at,\n\
                customer_id: sale.customer_id,\n\
                salesperson_id: sale.salesperson_id,\n\
                vin: veh.vin,\n\
            }},\n\
        )\n\
        .inner_join(\n\
            customers,\n\
            \\(row, cust) -> row.customer_id == cust.id,\n\
            \\(row, cust) -> {{\n\
                sale_id: row.sale_id,\n\
                sale_price_cents: row.sale_price_cents,\n\
                sold_at: row.sold_at,\n\
                salesperson_id: row.salesperson_id,\n\
                vin: row.vin,\n\
                customer_name: cust.full_name,\n\
            }},\n\
        )\n\
        .inner_join(\n\
            salespeople,\n\
            \\(row, sp) -> row.salesperson_id == sp.id,\n\
            \\(row, sp) -> {{\n\
                sale_id: row.sale_id,\n\
                sale_price_cents: row.sale_price_cents,\n\
                sold_at: row.sold_at,\n\
                vin: row.vin,\n\
                customer_name: row.customer_name,\n\
                salesperson_name: sp.full_name,\n\
            }},\n\
        );\n\
    paginate(joined.sort(:sold_at desc).limit(eff_cap), page.limit, page.offset)\n\
}}\n\n\
/// Summarizes closed deals per salesperson in domain {i}.\n\
query leaderboard_{i}(active_only: bool) {{\n\
    var staff = salespeople;\n\
    if active_only {{\n\
        staff = staff.filter(\\row -> row.active);\n\
    }}\n\
    staff\n\
        .left_join(\n\
            sales_{i},\n\
            \\(person, sale) -> person.id == sale.salesperson_id,\n\
            \\(person, sale) -> {{\n\
                id: person.id,\n\
                full_name: person.full_name,\n\
                sale_price_cents: sale.sale_price_cents,\n\
            }},\n\
        )\n\
        .group_by(:id, :full_name, \\row -> {{\n\
            id: row.id,\n\
            full_name: row.full_name,\n\
            deals_closed: count(row.sale_price_cents),\n\
            total_revenue_cents: sum(row.sale_price_cents),\n\
        }})\n\
        .sort(:total_revenue_cents desc unknowns_last, :full_name asc)\n\
}}\n\n\
/// Partially updates a vehicle's editable fields.\n\
modify update_{i}(vehicle_id: text, patch: VehiclePatch{i}) {{\n\
    let (set_price, next_price) = match patch.price_cents {{\n\
        Patch::Keep => (false, 0),\n\
        Patch::Set(val) => (true, val),\n\
    }};\n\
    let (set_mileage, next_mileage) = match patch.mileage {{\n\
        Patch::Keep => (false, 0),\n\
        Patch::Set(val) => (true, val),\n\
    }};\n\
    let (set_featured, next_featured) = match patch.featured {{\n\
        Patch::Keep => (false, false),\n\
        Patch::Set(val) => (true, val),\n\
    }};\n\
    let (set_notes, next_notes) = match patch.notes {{\n\
        Patch::Keep => (false, (unknown : Maybe<text>)),\n\
        Patch::Set(val) => (true, val),\n\
    }};\n\
    vehicles_{i}\n\
        .filter(\\vehicle -> vehicle.id == vehicle_id)\n\
        .update(\\vehicle -> vehicle {{\n\
            price_cents: if set_price {{ next_price }} else {{ vehicle.price_cents }},\n\
            mileage: if set_mileage {{ next_mileage }} else {{ vehicle.mileage }},\n\
            featured: if set_featured {{ next_featured }} else {{ vehicle.featured }},\n\
            notes: if set_notes {{ next_notes }} else {{ vehicle.notes }},\n\
        }})\n\
        .returning(\\vehicle -> {{\n\
            id: vehicle.id,\n\
            price_cents: vehicle.price_cents,\n\
            mileage: vehicle.mileage,\n\
            featured: vehicle.featured,\n\
            notes: vehicle.notes,\n\
        }})\n\
}}\n\n\
/// Inserts or updates a customer by email.\n\
modify upsert_customer_{i}(id: text, full_name: text, email: text, phone: Maybe<text>) {{\n\
    customers\n\
        .insert({{ id: id, full_name: full_name, email: email, phone: phone }})\n\
        .on_conflict(:email, \\(existing, excluded) -> existing {{\n\
            full_name: excluded.full_name,\n\
            phone: excluded.phone,\n\
        }})\n\
        .returning(\\customer -> {{ id: customer.id }})\n\
}}\n\n\
/// Deletes a scheduled test drive by ID.\n\
modify delete_drive_{i}(drive_id: text) {{\n\
    drives_{i}\n\
        .filter(\\drive -> drive.id == drive_id)\n\
        .delete()\n\
}}\n"
    );

    for k in 0..extra_ops {
        let cap_expr = if uses_clamp {
            format!("clamp_limit(limit, {})", 50 + k * 10)
        } else {
            format!("limit")
        };
        let _ = write!(
            out,
            "\n\
/// Extra report query {k} for scaling single-file analysis and LSP features.\n\
query extra_report_{i}_{k}(location_id: Maybe<int>, max_price: Maybe<int>, limit: int) {{\n\
    let capped = {cap_expr};\n\
    available_{i}(location_id, max_price)\n\
        .filter(\\row -> row.year >= {})\n\
        .inner_join(\n\
            models,\n\
            \\(veh, model) -> veh.model_id == model.id,\n\
            \\(veh, model) -> {{\n\
                id: veh.id,\n\
                vin: veh.vin,\n\
                year: veh.year,\n\
                price_cents: veh.price_cents,\n\
                model_name: model.name,\n\
            }},\n\
        )\n\
        .sort(:price_cents asc, :year desc)\n\
        .limit(capped)\n\
}}\n\n\
/// Extra price adjustment {k}.\n\
modify extra_discount_{i}_{k}(vehicle_id: text, delta_cents: int) {{\n\
    vehicles_{i}\n\
        .filter(\\row -> row.id == vehicle_id && row.price_cents > delta_cents)\n\
        .update(\\row -> row {{ price_cents: row.price_cents - delta_cents }})\n\
}}\n",
            2015 + (k % 10)
        );
    }

    out
}

fn generate_noise(j: usize) -> String {
    format!(
        "\
// Unrelated module with a colliding `PageOpts` struct name and no `common` imports.
import schema::locations;

struct PageOpts {{
    limit: int,
    offset: int,
}}

fn local_bound_{j}(n: int) -> int {{
    if n < 0 {{ 0 }} else {{ n }}
}}

query noise_locations_{j}(opts: PageOpts) {{
    let safe_limit = local_bound_{j}(opts.limit);
    locations
        .sort(:name asc)
        .offset(opts.offset)
        .limit(safe_limit)
        .map(\\loc -> {{ id: loc.id, name: loc.name }})
}}
"
    )
}

fn generate_project(scale: Scale) -> GeneratedProject {
    let schema_sql = generate_ddl(DdlKind::Sqlite, scale.domains);
    let common_src = generate_common();
    let mut queries_src = String::new();
    let mut domains = Vec::with_capacity(scale.domains);
    let mut clamp_limit_domains = 0;
    for i in 0..scale.domains {
        let name = format!("domain_{i}");
        let extra = if i == 0 { scale.extra_ops } else { 0 };
        let src = generate_domain(i, extra);
        if i % 2 == 0 {
            clamp_limit_domains += 1;
        }
        let _ = writeln!(queries_src, "import {name};");
        domains.push((name, src));
    }
    let mut noise = Vec::with_capacity(scale.noise_files);
    for j in 0..scale.noise_files {
        noise.push((format!("noise_{j}"), generate_noise(j)));
    }
    let all_srcs = std::iter::once(common_src.as_str())
        .chain(std::iter::once(queries_src.as_str()))
        .chain(domains.iter().map(|(_, s)| s.as_str()))
        .chain(noise.iter().map(|(_, s)| s.as_str()));
    let mut total_lines = 0;
    let mut total_bytes = 0;
    for s in all_srcs {
        total_lines += s.lines().count();
        total_bytes += s.len();
    }
    let domain0_lines = domains[0].1.lines().count();
    let domain0_bytes = domains[0].1.len();
    GeneratedProject {
        scale,
        schema_sql,
        common_src,
        queries_src,
        domains,
        noise,
        total_lines,
        total_bytes,
        domain0_lines,
        domain0_bytes,
        clamp_limit_domains,
    }
}

fn bench_name(group: &str, case: &str, size: &str) -> String {
    format!("{group}/{case}/{size}")
}

fn any_enabled(suite: &harness::Suite, names: &[String]) -> bool {
    names.iter().any(|n| suite.enabled(n))
}

fn run_ddl_benchmarks(suite: &mut harness::Suite) {
    let dialects: [(&str, DdlKind, &dyn Dialect); 3] = [
        ("sqlite", DdlKind::Sqlite, &SqliteDialect),
        ("postgres", DdlKind::Postgres, &PgDialect),
        ("mysql", DdlKind::Mysql, &MysqlDialect),
    ];
    for (dialect_name, kind, dialect) in dialects {
        for scale in SCALES {
            let name = bench_name("ddl", dialect_name, scale.name);
            if !suite.enabled(&name) {
                continue;
            }
            let ddl = generate_ddl(kind, scale.domains);
            let expected_tables = CORE_TABLES + scale.domains * TABLES_PER_DOMAIN;
            let catalog = dialect
                .load_schema_ddl(&ddl)
                .unwrap_or_else(|e| panic!("DDL load failed for {name}: {e}"));
            assert_eq!(catalog.tables.len(), expected_tables, "{name}");
            let notes = format!(
                "{} tables, {} lines, {} bytes",
                expected_tables,
                ddl.lines().count(),
                ddl.len()
            );
            suite.bench(&name, &notes, || {
                dialect.load_schema_ddl(&ddl).expect("ddl")
            });
        }
    }
}

fn run_scale_benchmarks(suite: &mut harness::Suite, scale: Scale) {
    let s = scale.name;
    let n_analyze = bench_name("lsp", "analyze_project", s);
    let n_edit = bench_name("lsp", "edit_reanalyze", s);
    let n_edit_single = (s == "large").then(|| bench_name("lsp", "edit_single_open", s));
    let n_edit_shared = (s == "medium").then(|| bench_name("lsp", "edit_shared_reanalyze", s));
    let n_sem_tokens = bench_name("lsp", "semantic_tokens", s);
    let n_hover = bench_name("lsp", "hover", s);
    let n_comp_dot = bench_name("lsp", "completion_dot", s);
    let n_comp_scope = bench_name("lsp", "completion_scope", s);
    let n_goto_local = bench_name("lsp", "goto_def_local", s);
    let n_goto_cross = bench_name("lsp", "goto_def_cross_file", s);
    let n_goto_schema = bench_name("lsp", "goto_def_schema", s);
    let n_refs_open = bench_name("lsp", "references_open", s);
    let n_refs_closed = bench_name("lsp", "references_closed", s);
    let n_doc_syms = bench_name("lsp", "document_symbols", s);
    let n_inlay = bench_name("lsp", "inlay_hints", s);
    let n_sig = bench_name("lsp", "signature_help", s);

    let n_lex = bench_name("compiler", "lex", s);
    let n_parse = bench_name("compiler", "parse", s);
    let n_typecheck = bench_name("compiler", "typecheck", s);
    let n_analysis = bench_name("compiler", "analysis", s);
    let n_pretty = bench_name("compiler", "pretty", s);
    let n_compile = bench_name("compiler", "compile", s);

    let lsp_disk_names: Vec<String> = [
        &n_edit,
        &n_sem_tokens,
        &n_hover,
        &n_comp_dot,
        &n_comp_scope,
        &n_goto_local,
        &n_goto_cross,
        &n_goto_schema,
        &n_refs_open,
        &n_refs_closed,
        &n_doc_syms,
        &n_inlay,
        &n_sig,
    ]
    .into_iter()
    .cloned()
    .chain(n_edit_single.clone())
    .chain(n_edit_shared.clone())
    .collect();

    let all_names: Vec<String> = lsp_disk_names
        .iter()
        .cloned()
        .chain([
            n_analyze.clone(),
            n_lex.clone(),
            n_parse.clone(),
            n_typecheck.clone(),
            n_analysis.clone(),
            n_pretty.clone(),
            n_compile.clone(),
        ])
        .collect();

    if !any_enabled(suite, &all_names) {
        return;
    }

    let proj = generate_project(scale);
    let dialect = SqliteDialect;
    let catalog: Catalog = dialect
        .load_schema_ddl(&proj.schema_sql)
        .expect("load generated sqlite DDL");
    assert_eq!(catalog.tables.len(), proj.table_count());

    let project_notes = proj.project_notes();
    let domain0_notes = proj.domain0_notes();
    let mem_loader = proj.build_memory_loader();

    // Full-project analyze_with_loader (in-memory loader, no disk I/O).
    if suite.enabled(&n_analyze) {
        let out = analyze_with_loader(
            Vec::new(),
            &proj.queries_src,
            &mem_loader,
            &catalog,
            &dialect,
        );
        assert!(
            out.diagnostics.is_empty(),
            "{n_analyze} diagnostics: {:#?}",
            out.diagnostics
        );
        assert!(out.module.is_some(), "{n_analyze} missing module");
        suite.bench(&n_analyze, &project_notes, || {
            analyze_with_loader(
                Vec::new(),
                &proj.queries_src,
                &mem_loader,
                &catalog,
                &dialect,
            )
        });
    }

    // Materialize disk project and open WorldStates only when LSP feature/edit benchmarks run.
    if any_enabled(suite, &lsp_disk_names) {
        let disk = DiskProject::materialize(&proj);
        let domain0_src = proj.domain0_src();
        let domain0_uri = disk.domain_uris[0].clone();

        // Multi-tab edit re-analysis on `domain_0`.
        if suite.enabled(&n_edit) {
            let mut state = disk.open_subset(&proj, scale.edit_open_domains);
            let open_tabs = scale.edit_open_domains + 2;
            let text_a = domain0_src.to_string();
            let text_b = domain0_src.replacen("let edit_tag = 1;", "let edit_tag = 2;", 1);
            assert_ne!(text_a, text_b);
            let updates = state.update_doc(&domain0_uri, 2, text_b.clone());
            assert!(
                updates.iter().any(|(u, _)| u == &domain0_uri),
                "{n_edit} missing updated domain_0 entry"
            );
            assert_clean(updates);
            let mut ctx = (state, 3i32, true);
            let notes = format!("{open_tabs} open tabs; {project_notes}");
            suite.bench_with(
                &n_edit,
                &notes,
                &mut ctx,
                |(_, ver, use_a)| {
                    let v = *ver;
                    *ver += 1;
                    let text = if *use_a { text_a.clone() } else { text_b.clone() };
                    *use_a = !*use_a;
                    (v, text)
                },
                |(st, _, _), (v, text)| st.update_doc(&domain0_uri, v, text),
                |_, out| drop(out),
            );
        }

        // Single-open-tab edit on `large` to isolate `reanalyze_siblings` overhead.
        if let Some(ref name) = n_edit_single
            && suite.enabled(name)
        {
            let mut state = WorldState::new();
            assert_clean(state.open_doc(domain0_uri.clone(), 1, domain0_src.to_string()));
            let text_a = domain0_src.to_string();
            let text_b = domain0_src.replacen("let edit_tag = 1;", "let edit_tag = 2;", 1);
            let updates = state.update_doc(&domain0_uri, 2, text_b.clone());
            assert_eq!(updates.len(), 1, "{name}");
            assert_clean(updates);
            let mut ctx = (state, 3i32, true);
            let notes = format!("1 open tab; {domain0_notes}");
            suite.bench_with(
                name,
                &notes,
                &mut ctx,
                |(_, ver, use_a)| {
                    let v = *ver;
                    *ver += 1;
                    let text = if *use_a { text_a.clone() } else { text_b.clone() };
                    *use_a = !*use_a;
                    (v, text)
                },
                |(st, _, _), (v, text)| st.update_doc(&domain0_uri, v, text),
                |_, out| drop(out),
            );
        }

        // Editing shared `common.rpcql` while dependent tabs are open.
        if let Some(ref name) = n_edit_shared
            && suite.enabled(name)
        {
            let mut state = disk.open_subset(&proj, scale.edit_open_domains);
            let open_tabs = scale.edit_open_domains + 2;
            let text_a = proj.common_src.clone();
            let text_b = proj
                .common_src
                .replacen("let shared_tag = 1;", "let shared_tag = 2;", 1);
            assert_ne!(text_a, text_b);
            let updates = state.update_doc(&disk.common_uri, 2, text_b.clone());
            assert!(
                updates.iter().any(|(u, _)| u == &disk.common_uri),
                "{name} missing updated common entry"
            );
            assert_clean(updates);
            let mut ctx = (state, 3i32, true);
            let notes = format!("{open_tabs} open tabs; edit common.rpcql; {project_notes}");
            suite.bench_with(
                name,
                &notes,
                &mut ctx,
                |(_, ver, use_a)| {
                    let v = *ver;
                    *ver += 1;
                    let text = if *use_a { text_a.clone() } else { text_b.clone() };
                    *use_a = !*use_a;
                    (v, text)
                },
                |(st, _, _), (v, text)| st.update_doc(&disk.common_uri, v, text),
                |_, out| drop(out),
            );
        }

        // Read-only LSP features on `domain_0` (only open all docs if `references_open` runs).
        let read_names = [
            n_sem_tokens.clone(),
            n_hover.clone(),
            n_comp_scope.clone(),
            n_goto_local.clone(),
            n_goto_cross.clone(),
            n_goto_schema.clone(),
            n_refs_open.clone(),
            n_doc_syms.clone(),
            n_inlay.clone(),
            n_sig.clone(),
        ];
        if any_enabled(suite, &read_names) {
            let state = if suite.enabled(&n_refs_open) {
                disk.open_all(&proj)
            } else {
                let mut st = WorldState::new();
                assert_clean(st.open_doc(domain0_uri.clone(), 1, domain0_src.to_string()));
                st
            };
            let doc0 = state.get(&domain0_uri).expect("domain_0 open");

            if suite.enabled(&n_sem_tokens) {
                let res = features::semantic_tokens_full(doc0);
                let count = match &res {
                    SemanticTokensResult::Tokens(t) => t.data.len(),
                    SemanticTokensResult::Partial(p) => p.data.len(),
                };
                assert!(count > 200, "{n_sem_tokens} too few tokens: {count}");
                let notes = format!("{count} tokens; {domain0_notes}");
                suite.bench(&n_sem_tokens, &notes, || features::semantic_tokens_full(doc0));
            }

            if suite.enabled(&n_hover) {
                let pos = pos_of(domain0_src, "paginate(sorted", 2);
                let hover = features::hover(doc0, pos)
                    .unwrap_or_else(|| panic!("{n_hover} returned None"));
                let _ = hover;
                suite.bench(&n_hover, &domain0_notes, || features::hover(doc0, pos));
            }

            if suite.enabled(&n_comp_scope) {
                let pos = pos_of(domain0_src, "paginate(sorted", 0);
                let comp = features::completion(doc0, pos)
                    .unwrap_or_else(|| panic!("{n_comp_scope} returned None"));
                let count = match &comp {
                    CompletionResponse::Array(items) => items.len(),
                    CompletionResponse::List(list) => list.items.len(),
                };
                assert!(count > 30, "{n_comp_scope} too few items: {count}");
                let notes = format!("{count} items; {domain0_notes}");
                suite.bench(&n_comp_scope, &notes, || features::completion(doc0, pos));
            }

            if suite.enabled(&n_goto_local) {
                let pos = pos_of(domain0_src, "available_0(location_id, unknown)", 2);
                let def = features::goto_definition(doc0, pos)
                    .unwrap_or_else(|| panic!("{n_goto_local} returned None"));
                let GotoDefinitionResponse::Scalar(loc) = def else {
                    panic!("{n_goto_local} expected scalar location");
                };
                assert_eq!(loc.uri, domain0_uri, "{n_goto_local}");
                suite.bench(&n_goto_local, &domain0_notes, || {
                    features::goto_definition(doc0, pos)
                });
            }

            if suite.enabled(&n_goto_cross) {
                let pos = pos_of(domain0_src, "paginate(sorted", 2);
                let def = features::goto_definition(doc0, pos)
                    .unwrap_or_else(|| panic!("{n_goto_cross} returned None"));
                let GotoDefinitionResponse::Scalar(loc) = def else {
                    panic!("{n_goto_cross} expected scalar location");
                };
                assert_eq!(loc.uri, disk.common_uri, "{n_goto_cross}");
                suite.bench(&n_goto_cross, &domain0_notes, || {
                    features::goto_definition(doc0, pos)
                });
            }

            if suite.enabled(&n_goto_schema) {
                let pos = pos_of(domain0_src, "veh.price_cents", 6);
                let def = features::goto_definition(doc0, pos)
                    .unwrap_or_else(|| panic!("{n_goto_schema} returned None"));
                let GotoDefinitionResponse::Scalar(loc) = def else {
                    panic!("{n_goto_schema} expected scalar location");
                };
                assert_eq!(loc.uri, disk.schema_uri, "{n_goto_schema}");
                let notes = format!(
                    "{} tables in schema.sql; {domain0_notes}",
                    proj.table_count()
                );
                suite.bench(&n_goto_schema, &notes, || {
                    features::goto_definition(doc0, pos)
                });
            }

            if suite.enabled(&n_refs_open) {
                let common_doc = state.get(&disk.common_uri).expect("common open");
                let pos = pos_of(&proj.common_src, "fn clamp_limit", 4);
                let refs = features::references(&state, common_doc, pos, true)
                    .unwrap_or_else(|| panic!("{n_refs_open} returned None"));
                assert!(
                    refs.len() >= 2 + proj.clamp_limit_domains,
                    "{n_refs_open} expected cross-file refs, got {}",
                    refs.len()
                );
                let notes = format!("{} refs, all {} files open", refs.len(), proj.file_count());
                suite.bench(&n_refs_open, &notes, || {
                    features::references(&state, common_doc, pos, true)
                });
            }

            if suite.enabled(&n_doc_syms) {
                let syms = features::document_symbols(doc0);
                let count = match &syms {
                    DocumentSymbolResponse::Flat(v) => v.len(),
                    DocumentSymbolResponse::Nested(v) => v.len(),
                };
                assert!(count >= 14, "{n_doc_syms} too few symbols: {count}");
                let notes = format!("{count} top-level symbols; {domain0_notes}");
                suite.bench(&n_doc_syms, &notes, || features::document_symbols(doc0));
            }

            if suite.enabled(&n_inlay) {
                let range = full_range(domain0_src);
                let hints = features::inlay_hints(doc0, range);
                assert!(hints.len() >= 10, "{n_inlay} too few hints: {}", hints.len());
                let notes = format!("{} hints; {domain0_notes}", hints.len());
                suite.bench(&n_inlay, &notes, || features::inlay_hints(doc0, range));
            }

            if suite.enabled(&n_sig) {
                let pos = pos_of(domain0_src, "available_0(location_id, unknown)", 25);
                let sig = features::signature_help(doc0, pos)
                    .unwrap_or_else(|| panic!("{n_sig} returned None"));
                assert_eq!(sig.active_parameter, Some(1), "{n_sig}: {sig:?}");
                assert!(
                    sig.signatures
                        .first()
                        .is_some_and(|si| si.label.contains("available_0")),
                    "{n_sig}: {sig:?}"
                );
                suite.bench(&n_sig, &domain0_notes, || features::signature_help(doc0, pos));
            }
        }

        // Dot completion on an incomplete recovered `row.` expression.
        if suite.enabled(&n_comp_dot) {
            let dot_src = domain0_src.replacen("row.year >= min_year", "row. >= min_year", 1);
            assert_ne!(dot_src, domain0_src);
            let mut dot_state = WorldState::new();
            let _ = dot_state.open_doc(domain0_uri.clone(), 1, dot_src.clone());
            let doc_dot = dot_state.get(&domain0_uri).expect("dot doc open");
            let pos = pos_of(&dot_src, "row. >=", 4);
            let comp = features::completion(doc_dot, pos)
                .unwrap_or_else(|| panic!("{n_comp_dot} returned None"));
            let CompletionResponse::Array(items) = comp else {
                panic!("{n_comp_dot} expected completion array");
            };
            let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
            assert!(labels.contains(&"year"), "{n_comp_dot}: {labels:?}");
            assert!(labels.contains(&"price_cents"), "{n_comp_dot}: {labels:?}");
            let notes = format!("{} fields; {domain0_notes}", labels.len());
            suite.bench(&n_comp_dot, &notes, || features::completion(doc_dot, pos));
        }

        // Cross-file references when only `common.rpcql` is open and siblings are closed on disk.
        if suite.enabled(&n_refs_closed) {
            let mut closed_state = WorldState::new();
            assert_clean(closed_state.open_doc(
                disk.common_uri.clone(),
                1,
                proj.common_src.clone(),
            ));
            let common_doc = closed_state.get(&disk.common_uri).expect("common open");
            let pos = pos_of(&proj.common_src, "fn clamp_limit", 4);
            let refs = features::references(&closed_state, common_doc, pos, true)
                .unwrap_or_else(|| panic!("{n_refs_closed} returned None"));
            assert!(
                refs.len() >= 2 + proj.clamp_limit_domains,
                "{n_refs_closed} expected cross-file refs, got {}",
                refs.len()
            );
            let dom_word = if proj.clamp_limit_domains == 1 {
                "domain"
            } else {
                "domains"
            };
            let notes = format!(
                "{} refs, 1 open / {} closed ({} matching {dom_word})",
                refs.len(),
                proj.file_count() - 1,
                proj.clamp_limit_domains
            );
            suite.bench(&n_refs_closed, &notes, || {
                features::references(&closed_state, common_doc, pos, true)
            });
        }
    }

    // Compiler phase benchmarks.
    let domain0_src = proj.domain0_src();
    if suite.enabled(&n_lex) {
        let tokens = lexer::lex(domain0_src).expect("lex domain_0");
        assert!(tokens.len() > 200, "{n_lex}");
        let notes = format!("{} tokens; {domain0_notes}", tokens.len());
        suite.bench(&n_lex, &notes, || lexer::lex(domain0_src).expect("lex"));
    }

    if suite.enabled(&n_parse) {
        let tokens = lexer::lex(domain0_src).expect("lex domain_0");
        let program = parser::parse(tokens.clone()).expect("parse domain_0");
        assert!(!program.items.is_empty(), "{n_parse}");
        let notes = format!("{} tokens; {domain0_notes}", tokens.len());
        let mut ctx = tokens;
        suite.bench_with(
            &n_parse,
            &notes,
            &mut ctx,
            |toks| toks.clone(),
            |_, toks| parser::parse(toks).expect("parse"),
            |_, prog| drop(prog),
        );
    }

    if suite.enabled(&n_typecheck) || suite.enabled(&n_analysis) {
        let graph = loader::load_graph(&proj.queries_src, &mem_loader);
        assert!(
            graph.diagnostics.is_empty(),
            "load_graph diagnostics: {:#?}",
            graph.diagnostics
        );
        let module = checker::check_graph_and_lower(&graph, &catalog, &dialect)
            .unwrap_or_else(|e| panic!("check_graph_and_lower failed: {e:#?}"));
        assert!(!module.queries.is_empty(), "expected queries in module");

        if suite.enabled(&n_typecheck) {
            let notes = format!("includes analysis; {project_notes}");
            suite.bench(&n_typecheck, &notes, || {
                checker::check_graph_and_lower(&graph, &catalog, &dialect).expect("typecheck")
            });
        }

        if suite.enabled(&n_analysis) {
            let empty_spans = HashMap::new();
            let ref_schema = analysis::analyze_module(&module, &catalog, &empty_spans)
                .unwrap_or_else(|e| panic!("analyze_module failed: {e:#?}"));
            assert_eq!(ref_schema.tables.len(), proj.table_count(), "{n_analysis}");
            let notes = format!(
                "{} queries, {} mods; {project_notes}",
                module.queries.len(),
                module.modifications.len()
            );
            suite.bench(&n_analysis, &notes, || {
                analysis::analyze_module(&module, &catalog, &empty_spans).expect("analysis")
            });
        }
    }

    if suite.enabled(&n_pretty) {
        let lex_out = lexer::lex_lossy(domain0_src);
        assert!(lex_out.errors.is_empty(), "{n_pretty}");
        let program = parser::parse(lex_out.tokens).expect("parse for pretty");
        let printed = pretty::pretty_program_with_comments(&program, &lex_out.comments);
        assert!(printed.len() > domain0_src.len() / 2, "{n_pretty}");
        let notes = format!("{} out bytes; {domain0_notes}", printed.len());
        suite.bench(&n_pretty, &notes, || {
            pretty::pretty_program_with_comments(&program, &lex_out.comments)
        });
    }

    if suite.enabled(&n_compile) {
        let compiled = compile_with_loader(&proj.queries_src, &mem_loader, &catalog, &dialect)
            .unwrap_or_else(|e| panic!("compile_with_loader failed: {e:#?}"));
        assert!(!compiled.module.queries.is_empty(), "{n_compile}");
        suite.bench(&n_compile, &project_notes, || {
            compile_with_loader(&proj.queries_src, &mem_loader, &catalog, &dialect)
                .expect("compile")
        });
    }
}

fn main() {
    let mut suite = harness::Suite::from_args("crates");
    for scale in SCALES {
        run_scale_benchmarks(&mut suite, scale);
    }
    run_ddl_benchmarks(&mut suite);
}
