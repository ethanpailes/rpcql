package main

import (
	"context"
	"errors"
	"fmt"
)

type StatusCode string

const (
	CodeOK                 StatusCode = "OK"
	CodeInvalidArgument    StatusCode = "INVALID_ARGUMENT"
	CodeNotFound           StatusCode = "NOT_FOUND"
	CodeFailedPrecondition StatusCode = "FAILED_PRECONDITION"
	CodeInternal           StatusCode = "INTERNAL"
)

type StatusError struct {
	Code    StatusCode
	Message string
}

func (statusErr *StatusError) Error() string {
	return fmt.Sprintf("%s: %s", statusErr.Code, statusErr.Message)
}

func NewStatusError(code StatusCode, message string) error {
	return &StatusError{Code: code, Message: message}
}

type Context struct {
	context.Context
	RequestID string
}

func NewRPCContext(parent context.Context, requestID string) Context {
	return Context{Context: parent, RequestID: requestID}
}

func Invoke[Response any](rpcCtx Context, method string, call func(Context) (Response, error)) (Response, StatusCode, error) {
	response, err := call(rpcCtx)
	if err == nil {
		return response, CodeOK, nil
	}
	var statusErr *StatusError
	if errors.As(err, &statusErr) {
		return response, statusErr.Code, statusErr
	}
	return response, CodeInternal, NewStatusError(CodeInternal, fmt.Sprintf("%s: %v", method, err))
}
