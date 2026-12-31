import { existsSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const require = createRequire(import.meta.url);
const here = dirname(fileURLToPath(import.meta.url));

function loadAddon() {
  const candidates = [];
  if (process.env.RPCQL_MYSQL_NODE) {
    candidates.push(process.env.RPCQL_MYSQL_NODE);
  } else {
    candidates.push(
      resolve(here, "build/Release/rpcqlmysql.node"),
      resolve(here, "build/rpcqlmysql.node"),
    );
  }
  for (const candidate of candidates) {
    if (existsSync(candidate)) {
      return require(candidate);
    }
  }
  throw new Error(
    `rpcqlmysql: native addon not found (tried: ${candidates.join(", ")}; ` +
      `run \`npm run build\` in node/rpcqlmysql or set RPCQL_MYSQL_NODE)`,
  );
}

const addon = loadAddon();
const modules = new Map();

function loadModule(moduleJson) {
  let mod = modules.get(moduleJson);
  if (mod === undefined) {
    mod = addon.moduleLoad(moduleJson);
    modules.set(moduleJson, mod);
  }
  return mod;
}

function decodeParsedPlan(parsed) {
  if (parsed === null) return null;
  const params = parsed.params.map((item) => {
    if (item.kind === "null") return null;
    if (item.kind === "blob") return Uint8Array.from(Buffer.from(item.value, "base64"));
    return item.value;
  });
  return { sql: parsed.sql, params };
}

function decodePlan(raw) {
  return decodeParsedPlan(JSON.parse(raw));
}

export function introspectSql() {
  return addon.introspectSql();
}

export function planQuery(moduleJson, query, argsJson) {
  const mod = loadModule(moduleJson);
  const plan = decodePlan(addon.planQueryJson(mod, query, argsJson));
  if (plan === null) throw new Error("rpcqlmysql: unexpected null query plan");
  return plan;
}

export function planQueryValue(moduleJson, query, argsJson) {
  const mod = loadModule(moduleJson);
  const parsed = JSON.parse(addon.planQueryValueJson(mod, query, argsJson));
  const queries = parsed.queries.map((slot) => {
    const sql = decodeParsedPlan(slot.sql);
    if (sql === null) throw new Error("rpcqlmysql: unexpected null query slot plan");
    return { sql, cardinality: slot.cardinality };
  });
  return { queries, template: parsed.template };
}

export function planMod(moduleJson, modify, argsJson) {
  const mod = loadModule(moduleJson);
  return decodePlan(addon.planModJson(mod, modify, argsJson));
}

export function verifySchema(moduleJson, columns) {
  const mod = loadModule(moduleJson);
  addon.verifySchemaJson(mod, JSON.stringify(columns));
}
