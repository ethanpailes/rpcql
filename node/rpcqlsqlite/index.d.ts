/// <reference lib="esnext.disposable" />

export interface Executor {
  queryJson(moduleJson: string, query: string, argsJson: string): string;
  queryValueJson(moduleJson: string, query: string, argsJson: string): string;
  modCountJson(moduleJson: string, modify: string, argsJson: string): number;
  modRowsJson(moduleJson: string, modify: string, argsJson: string): string;
}

export declare class Transaction implements Executor {
  commit(): void;
  rollback(): void;
  [Symbol.dispose](): void;
  queryJson(moduleJson: string, query: string, argsJson: string): string;
  queryValueJson(moduleJson: string, query: string, argsJson: string): string;
  modCountJson(moduleJson: string, modify: string, argsJson: string): number;
  modRowsJson(moduleJson: string, modify: string, argsJson: string): string;
}

export declare class Database implements Executor {
  static open(path: string): Database;
  execBatch(sql: string): void;
  beginImmediate(): Transaction;
  transaction<T>(fn: (tx: Transaction) => T): T;
  queryJson(moduleJson: string, query: string, argsJson: string): string;
  queryValueJson(moduleJson: string, query: string, argsJson: string): string;
  modCountJson(moduleJson: string, modify: string, argsJson: string): number;
  modRowsJson(moduleJson: string, modify: string, argsJson: string): string;
  close(): void;
  [Symbol.dispose](): void;
}

export declare function open(path: string): Database;
