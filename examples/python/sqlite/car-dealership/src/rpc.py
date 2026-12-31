"""Minimal stdlib-only RPC server, status, error, and context helpers."""

from __future__ import annotations

from collections.abc import Callable
from dataclasses import dataclass
from enum import Enum
import time
from typing import Any, TypeVar


class StatusCode(str, Enum):
    OK = "OK"
    INVALID_ARGUMENT = "INVALID_ARGUMENT"
    NOT_FOUND = "NOT_FOUND"
    FAILED_PRECONDITION = "FAILED_PRECONDITION"
    INTERNAL = "INTERNAL"


class RpcError(Exception):
    def __init__(self, code: StatusCode, message: str) -> None:
        super().__init__(message)
        self.code = code
        self.message = message


@dataclass(frozen=True)
class RpcContext:
    request_id: str


HandlerFn = TypeVar("HandlerFn", bound=Callable[[RpcContext, Any], Any])


class RpcServer:
    def __init__(self) -> None:
        self._handlers: dict[str, Callable[[RpcContext, Any], Any]] = {}

    def handler(self, method: str) -> Callable[[HandlerFn], HandlerFn]:
        def register(func: HandlerFn) -> HandlerFn:
            self._handlers[method] = func
            return func

        return register

    def call(self, context: RpcContext, method: str, request: Any = None) -> Any:
        started_at = time.perf_counter()
        try:
            handler_fn = self._handlers.get(method)
            if handler_fn is None:
                raise RpcError(StatusCode.NOT_FOUND, f"unknown method {method}")
            response = handler_fn(context, request)
        except RpcError as error:
            elapsed_ms = (time.perf_counter() - started_at) * 1000.0
            print(f"[{context.request_id}] {method} -> {error.code.value} ({elapsed_ms:.1f} ms): {error.message}")
            raise
        except Exception as error:
            elapsed_ms = (time.perf_counter() - started_at) * 1000.0
            print(f"[{context.request_id}] {method} -> {StatusCode.INTERNAL.value} ({elapsed_ms:.1f} ms): {error}")
            raise RpcError(StatusCode.INTERNAL, str(error)) from error
        elapsed_ms = (time.perf_counter() - started_at) * 1000.0
        print(f"[{context.request_id}] {method} -> {StatusCode.OK.value} ({elapsed_ms:.1f} ms)")
        return response
