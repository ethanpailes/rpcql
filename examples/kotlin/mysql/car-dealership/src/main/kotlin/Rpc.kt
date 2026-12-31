enum class StatusCode {
    OK,
    INVALID_ARGUMENT,
    NOT_FOUND,
    FAILED_PRECONDITION,
    INTERNAL,
}

class RpcException(
    val code: StatusCode,
    override val message: String,
    cause: Throwable? = null,
) : RuntimeException(message, cause)

data class RpcContext(val requestId: String)

sealed interface RpcResult<out T> {
    data class Ok<out T>(val value: T) : RpcResult<T>
    data class Err(val status: StatusCode, val message: String) : RpcResult<Nothing>
}

class RpcServer<State>(private val state: State) {
    private val handlers = LinkedHashMap<String, (RpcContext, State, Any?) -> Any?>()

    @Suppress("UNCHECKED_CAST")
    fun <Req, Resp> handle(method: String, handler: (RpcContext, State, Req) -> Resp) {
        handlers[method] = { context, currentState, request ->
            handler(context, currentState, request as Req)
        }
    }

    @Suppress("UNCHECKED_CAST")
    fun <Req, Resp> call(context: RpcContext, method: String, request: Req): RpcResult<Resp> {
        if (context.requestId.isBlank()) {
            val message = "requestId is required"
            println("[${context.requestId}] $method -> ${StatusCode.INVALID_ARGUMENT}: $message")
            return RpcResult.Err(StatusCode.INVALID_ARGUMENT, message)
        }
        val handler = handlers[method]
        if (handler == null) {
            val message = "unknown method $method"
            println("[${context.requestId}] $method -> ${StatusCode.NOT_FOUND}: $message")
            return RpcResult.Err(StatusCode.NOT_FOUND, message)
        }
        return try {
            val response = handler(context, state, request) as Resp
            println("[${context.requestId}] $method -> ${StatusCode.OK}")
            RpcResult.Ok(response)
        } catch (err: RpcException) {
            println("[${context.requestId}] $method -> ${err.code}: ${err.message}")
            RpcResult.Err(err.code, err.message)
        } catch (err: Exception) {
            val detail = err.message ?: err::class.simpleName ?: "unknown error"
            println("[${context.requestId}] $method -> ${StatusCode.INTERNAL}: $detail")
            RpcResult.Err(StatusCode.INTERNAL, detail)
        }
    }
}
