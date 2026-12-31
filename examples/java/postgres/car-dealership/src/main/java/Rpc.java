import java.util.HashMap;
import java.util.Map;
import java.util.Objects;

/** Minimal self-contained RPC status, error, context, and server (JDK stdlib only). */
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
    public interface Handler<State, Req, Resp> {
        Resp handle(RpcContext context, State state, Req request) throws Exception;
    }

    public static final class Server<State> {
        private final State state;
        private final Map<String, Handler<State, ?, ?>> handlers = new HashMap<>();

        public Server(State state) {
            this.state = Objects.requireNonNull(state, "state");
        }

        public <Req, Resp> void handle(String method, Handler<State, Req, Resp> handler) {
            handlers.put(
                    Objects.requireNonNull(method, "method"),
                    Objects.requireNonNull(handler, "handler"));
        }

        @SuppressWarnings("unchecked")
        public <Req, Resp> Resp call(RpcContext context, String method, Req request) {
            Objects.requireNonNull(context, "context");
            Handler<State, Req, Resp> handler = (Handler<State, Req, Resp>) handlers.get(method);
            if (handler == null) {
                throw new RpcException(StatusCode.NOT_FOUND, "unknown method: " + method);
            }
            try {
                return handler.handle(context, state, request);
            } catch (RpcException rpcError) {
                throw rpcError;
            } catch (Exception error) {
                String message = error.getMessage() != null ? error.getMessage() : error.toString();
                throw new RpcException(StatusCode.INTERNAL, message, error);
            }
        }
    }

    private Rpc() {}
}
