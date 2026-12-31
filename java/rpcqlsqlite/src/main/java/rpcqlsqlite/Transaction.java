package rpcqlsqlite;

/** Active SQLite write transaction. Rolls back on {@link #close()} unless {@link #commit()} was called. */
public final class Transaction implements Executor, AutoCloseable {
    private final Database database;
    private boolean done;

    Transaction(Database database) {
        this.database = database;
    }

    public void commit() {
        if (done) {
            return;
        }
        done = true;
        database.execBatch("COMMIT;");
    }

    public void rollback() {
        if (done) {
            return;
        }
        done = true;
        database.execBatch("ROLLBACK;");
    }

    @Override
    public void close() {
        rollback();
    }

    @Override
    public String queryJson(String moduleJson, String query, String argsJson) {
        return database.queryJson(moduleJson, query, argsJson);
    }

    @Override
    public String queryValueJson(String moduleJson, String query, String argsJson) {
        return database.queryValueJson(moduleJson, query, argsJson);
    }

    @Override
    public long modCountJson(String moduleJson, String modify, String argsJson) {
        return database.modCountJson(moduleJson, modify, argsJson);
    }

    @Override
    public String modRowsJson(String moduleJson, String modify, String argsJson) {
        return database.modRowsJson(moduleJson, modify, argsJson);
    }
}
