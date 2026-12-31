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

data class RpcResult<out T>(
    val status: StatusCode,
    val value: T? = null,
    val errorMessage: String? = null,
) {
    val isOk: Boolean get() = status == StatusCode.OK
}

inline fun <T> invoke(
    method: String,
    requestId: String,
    format: (T) -> String = { response -> response.toString() },
    handler: (RpcContext) -> T,
): RpcResult<T> {
    val context = RpcContext(requestId)
    return try {
        val response = handler(context)
        println("[$requestId] $method -> ${StatusCode.OK}: ${format(response)}")
        RpcResult(status = StatusCode.OK, value = response)
    } catch (err: RpcException) {
        println("[$requestId] $method -> ${err.code}: ${err.message}")
        RpcResult(status = err.code, errorMessage = err.message)
    } catch (err: Exception) {
        val detail = err.message ?: err::class.simpleName ?: "unknown error"
        println("[$requestId] $method -> ${StatusCode.INTERNAL}: $detail")
        RpcResult(status = StatusCode.INTERNAL, errorMessage = detail)
    }
}
