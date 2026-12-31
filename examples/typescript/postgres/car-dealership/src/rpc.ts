export type StatusCode =
  | "OK"
  | "INVALID_ARGUMENT"
  | "NOT_FOUND"
  | "FAILED_PRECONDITION"
  | "INTERNAL";

export class RpcError extends Error {
  readonly code: StatusCode;

  constructor(code: StatusCode, message: string, options?: ErrorOptions) {
    super(message, options);
    this.name = "RpcError";
    this.code = code;
  }
}

export interface RpcContext {
  readonly requestId: string;
}

export type RpcResult<Response> =
  | { readonly code: "OK"; readonly response: Response }
  | { readonly code: Exclude<StatusCode, "OK">; readonly message: string };

export async function invokeRpc<Request, Response>(
  method: string,
  context: RpcContext,
  request: Request,
  handler: (context: RpcContext, request: Request) => Response | Promise<Response>,
): Promise<RpcResult<Response>> {
  try {
    const response = await handler(context, request);
    return { code: "OK", response };
  } catch (error) {
    if (error instanceof RpcError && error.code !== "OK") {
      return { code: error.code, message: error.message };
    }
    const detail = error instanceof Error ? error.message : String(error);
    return { code: "INTERNAL", message: `${method}: ${detail}` };
  }
}
