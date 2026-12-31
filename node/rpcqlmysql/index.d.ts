export interface PlannedSql {
  readonly sql: string;
  readonly params: unknown[];
}

export interface PlannedQuerySlot {
  readonly sql: PlannedSql;
  readonly cardinality: "many" | "optional" | "one";
}

export interface PlannedQueryValue {
  readonly queries: readonly PlannedQuerySlot[];
  readonly template: unknown;
}

export interface ColumnInfo {
  readonly table: string;
  readonly column: string;
  readonly data_type: string;
  readonly column_type: string;
  readonly not_null: boolean;
}

export declare function introspectSql(): string;
export declare function planQuery(moduleJson: string, query: string, argsJson: string): PlannedSql;
export declare function planQueryValue(
  moduleJson: string,
  query: string,
  argsJson: string,
): PlannedQueryValue;
export declare function planMod(moduleJson: string, modify: string, argsJson: string): PlannedSql | null;
export declare function verifySchema(moduleJson: string, columns: readonly ColumnInfo[]): void;
