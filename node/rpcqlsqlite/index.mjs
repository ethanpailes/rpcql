import { existsSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const require = createRequire(import.meta.url);
const here = dirname(fileURLToPath(import.meta.url));

function loadAddon() {
  const candidates = [];
  if (process.env.RPCQL_SQLITE_NODE) {
    candidates.push(process.env.RPCQL_SQLITE_NODE);
  } else {
    candidates.push(
      resolve(here, "build/Release/rpcqlsqlite.node"),
      resolve(here, "build/rpcqlsqlite.node"),
    );
  }
  for (const candidate of candidates) {
    if (existsSync(candidate)) {
      return require(candidate);
    }
  }
  throw new Error(
    `rpcqlsqlite: native addon not found (tried: ${candidates.join(", ")}; ` +
      `run \`npm run build\` in node/rpcqlsqlite or set RPCQL_SQLITE_NODE)`,
  );
}

const addon = loadAddon();

/** Active SQLite write transaction. Rolls back on dispose unless commit() was called. */
export class Transaction {
  #db;
  #done = false;

  constructor(db) {
    this.#db = db;
  }

  commit() {
    if (this.#done) return;
    this.#done = true;
    this.#db.execBatch("COMMIT;");
  }

  rollback() {
    if (this.#done) return;
    this.#done = true;
    this.#db.execBatch("ROLLBACK;");
  }

  [Symbol.dispose]() {
    this.rollback();
  }

  queryJson(moduleJson, query, argsJson) {
    return this.#db.queryJson(moduleJson, query, argsJson);
  }

  queryValueJson(moduleJson, query, argsJson) {
    return this.#db.queryValueJson(moduleJson, query, argsJson);
  }

  modCountJson(moduleJson, modify, argsJson) {
    return this.#db.modCountJson(moduleJson, modify, argsJson);
  }

  modRowsJson(moduleJson, modify, argsJson) {
    return this.#db.modRowsJson(moduleJson, modify, argsJson);
  }
}

/** Open SQLite database managed by rpcql-sqlite with cached compiled modules. */
export class Database {
  #handle;
  #modules = new Map();

  constructor(handle) {
    this.#handle = handle;
  }

  static open(path) {
    return new Database(addon.open(path));
  }

  execBatch(sql) {
    addon.execBatch(this.#requireOpen(), sql);
  }

  beginImmediate() {
    this.execBatch("BEGIN IMMEDIATE;");
    return new Transaction(this);
  }

  /** Runs fn inside a BEGIN IMMEDIATE transaction, committing on return and rolling back on throw. */
  transaction(fn) {
    const tx = this.beginImmediate();
    try {
      const result = fn(tx);
      tx.commit();
      return result;
    } catch (err) {
      tx.rollback();
      throw err;
    }
  }

  queryJson(moduleJson, query, argsJson) {
    const db = this.#requireOpen();
    const mod = this.#loadModule(moduleJson);
    return addon.queryJson(db, mod, query, argsJson);
  }

  queryValueJson(moduleJson, query, argsJson) {
    const db = this.#requireOpen();
    const mod = this.#loadModule(moduleJson);
    return addon.queryValueJson(db, mod, query, argsJson);
  }

  modCountJson(moduleJson, modify, argsJson) {
    const db = this.#requireOpen();
    const mod = this.#loadModule(moduleJson);
    return addon.modCountJson(db, mod, modify, argsJson);
  }

  modRowsJson(moduleJson, modify, argsJson) {
    const db = this.#requireOpen();
    const mod = this.#loadModule(moduleJson);
    return addon.modRowsJson(db, mod, modify, argsJson);
  }

  close() {
    if (this.#handle === null) return;
    for (const mod of this.#modules.values()) {
      addon.moduleFree(mod);
    }
    this.#modules.clear();
    addon.close(this.#handle);
    this.#handle = null;
  }

  [Symbol.dispose]() {
    this.close();
  }

  #requireOpen() {
    if (this.#handle === null) {
      throw new Error("rpcqlsqlite: database is closed");
    }
    return this.#handle;
  }

  #loadModule(moduleJson) {
    let mod = this.#modules.get(moduleJson);
    if (mod === undefined) {
      mod = addon.moduleLoad(moduleJson);
      this.#modules.set(moduleJson, mod);
    }
    return mod;
  }
}

export function open(path) {
  return Database.open(path);
}
