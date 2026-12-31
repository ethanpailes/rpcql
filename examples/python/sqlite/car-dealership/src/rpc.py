"""Minimal stdlib-only RPC status, error, context, and logging helpers."""

from __future__ import annotations

from collections.abc import Callable
from dataclasses import dataclass
from enum import Enum
import time
from typing import TypeVar

ResponseType = TypeVar("ResponseType")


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


def call_rpc(
    method_name: str,
    context: RpcContext,
    handler: Callable[[], ResponseType],
) -> ResponseType:
    started_at = time.perf_counter()
    try:
        response = handler()
    except RpcError as error:
        elapsed_ms = (time.perf_counter() - started_at) * 1000.0
        print(f"[{context.request_id}] {method_name} -> {error.code.value} ({elapsed_ms:.1f} ms): {error.message}")
        raise
    except Exception as error:
        elapsed_ms = (time.perf_counter() - started_at) * 1000.0
        print(f"[{context.request_id}] {method_name} -> {StatusCode.INTERNAL.value} ({elapsed_ms:.1f} ms): {error}")
        raise RpcError(StatusCode.INTERNAL, str(error)) from error
    elapsed_ms = (time.perf_counter() - started_at) * 1000.0
    print(f"[{context.request_id}] {method_name} -> {StatusCode.OK.value} ({elapsed_ms:.1f} ms)")
    return response
