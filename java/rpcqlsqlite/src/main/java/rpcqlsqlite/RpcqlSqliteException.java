package rpcqlsqlite;

/** Raised when a call into {@code librpcql_sqlite} fails. */
public final class RpcqlSqliteException extends RuntimeException {
    public RpcqlSqliteException(String message) {
        super(message);
    }

    public RpcqlSqliteException(String message, Throwable cause) {
        super(message, cause);
    }
}
