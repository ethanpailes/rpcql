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
  | { readonly ok: true; readonly code: "OK"; readonly response: Response }
  | { readonly ok: false; readonly code: Exclude<StatusCode, "OK">; readonly message: string };

type AnyHandler<State> = (context: RpcContext, state: State, request: unknown) => unknown;

export class RpcServer<State> {
  readonly #state: State;
  readonly #handlers = new Map<string, AnyHandler<State>>();

  constructor(state: State) {
    this.#state = state;
  }

  handle<Request, Response>(
    method: string,
    handler: (context: RpcContext, state: State, request: Request) => Response | Promise<Response>,
  ): void {
    this.#handlers.set(method, handler as AnyHandler<State>);
  }

  async call<Request, Response>(
    context: RpcContext,
    method: string,
    request: Request,
  ): Promise<RpcResult<Response>> {
    const handler = this.#handlers.get(method);
    if (!handler) {
      return { ok: false, code: "NOT_FOUND", message: `unknown method: ${method}` };
    }
    try {
      const response = (await handler(context, this.#state, request)) as Response;
      return { ok: true, code: "OK", response };
    } catch (error) {
      if (error instanceof RpcError && error.code !== "OK") {
        return { ok: false, code: error.code, message: error.message };
      }
      const detail = error instanceof Error ? error.message : String(error);
      return { ok: false, code: "INTERNAL", message: `${method}: ${detail}` };
    }
  }
}
