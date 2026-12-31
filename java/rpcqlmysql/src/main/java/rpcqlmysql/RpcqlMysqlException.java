package rpcqlmysql;

/** Raised when a call into {@code librpcql_mysql} fails. */
public final class RpcqlMysqlException extends RuntimeException {
    public RpcqlMysqlException(String message) {
        super(message);
    }

    public RpcqlMysqlException(String message, Throwable cause) {
        super(message, cause);
    }
}
