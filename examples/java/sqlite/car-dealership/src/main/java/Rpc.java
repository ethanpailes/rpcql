import java.util.Objects;

/** Minimal self-contained RPC status, error, and context primitives (JDK stdlib only). */
public final class Rpc {
    public enum StatusCode {
        OK,
        INVALID_ARGUMENT,
        NOT_FOUND,
        FAILED_PRECONDITION,
        INTERNAL
    }

    public static final class RpcException extends RuntimeException {
        private final StatusCode code;

        public RpcException(StatusCode code, String message) {
            super(message);
            this.code = Objects.requireNonNull(code, "code");
        }

        public RpcException(StatusCode code, String message, Throwable cause) {
            super(message, cause);
            this.code = Objects.requireNonNull(code, "code");
        }

        public StatusCode code() {
            return code;
        }
    }

    public record RpcContext(String requestId) {}

    @FunctionalInterface
    public interface Handler<T> {
        T call(RpcContext context) throws Exception;
    }

    public static <T> T invoke(String requestId, Handler<T> handler) {
        try {
            return handler.call(new RpcContext(requestId));
        } catch (RpcException rpcError) {
            throw rpcError;
        } catch (Exception error) {
            String message = error.getMessage() != null ? error.getMessage() : error.toString();
            throw new RpcException(StatusCode.INTERNAL, message, error);
        }
    }

    private Rpc() {}
}
