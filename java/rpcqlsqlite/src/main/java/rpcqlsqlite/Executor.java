package rpcqlsqlite;

/** Implemented by {@link Database} and {@link Transaction} and consumed by generated SQLite clients. */
public interface Executor {
    String queryJson(String moduleJson, String query, String argsJson);

    String queryValueJson(String moduleJson, String query, String argsJson);

    long modCountJson(String moduleJson, String modify, String argsJson);

    String modRowsJson(String moduleJson, String modify, String argsJson);
}
