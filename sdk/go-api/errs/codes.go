package errs

// ErrCode is an RPC error code.
type ErrCode int

const (
	// OK indicates the operation was successful.
	OK ErrCode = 0

	// Canceled indicates the operation was canceled, typically by the caller.
	//
	// Encore generates this error code when cancellation is requested.
	Canceled ErrCode = 1

	// Unknown indicates an unknown error. For example, this error may be
	// returned if a Status value received from another address space belongs to
	// an error space that is not known in this address space, or if an API does
	// not return enough error information.
	//
	// Encore generates this error code in those cases.
	Unknown ErrCode = 2

	// InvalidArgument indicates the client specified an invalid argument.
	// Unlike FailedPrecondition, this indicates arguments that are problematic
	// regardless of the state of the system (for example, a malformed file name).
	//
	// Encore generates this error code if request data cannot be parsed.
	InvalidArgument ErrCode = 3

	// DeadlineExceeded indicates the operation expired before completion.
	// For operations that change the state of the system, this error may be
	// returned even if the operation completed successfully (for example, if a
	// response from the server was delayed past the deadline).
	//
	// Encore generates this error code when the deadline is exceeded.
	DeadlineExceeded ErrCode = 4

	// NotFound indicates a requested entity (such as a file or directory) was
	// not found.
	//
	// Encore does not generate this error code.
	NotFound ErrCode = 5

	// AlreadyExists indicates an attempt to create an entity failed because one
	// already exists.
	//
	// Encore does not generate this error code.
	AlreadyExists ErrCode = 6

	// PermissionDenied indicates the caller does not have permission to
	// execute the specified operation. It must not be used for rejections
	// caused by exhausting a resource (use ResourceExhausted instead), nor if
	// the caller cannot be identified (use Unauthenticated instead).
	//
	// Encore does not generate this error code.
	PermissionDenied ErrCode = 7

	// ResourceExhausted indicates a resource has been exhausted, such as a
	// per-user quota or available disk space.
	//
	// Encore generates this error code in out-of-memory and server overload
	// situations, or when a message exceeds the configured maximum size.
	ResourceExhausted ErrCode = 8

	// FailedPrecondition indicates the operation was rejected because the
	// system is not in a state required for execution (for example, calling
	// rmdir on a non-empty directory or a non-directory).
	//
	// A litmus test for deciding between FailedPrecondition, Aborted, and
	// Unavailable:
	//  (a) Use Unavailable if the client can retry just the failing call.
	//  (b) Use Aborted if the client should retry at a higher level
	//      (for example, restarting a read-modify-write sequence).
	//  (c) Use FailedPrecondition if the client should not retry until
	//      the system state has been explicitly fixed (for example, deleting
	//      files from a directory before retrying rmdir).
	//  (d) Use FailedPrecondition if the client performs a conditional
	//      Get/Update/Delete on a resource and the server state does not match
	//      the condition (for example, a conflicting read-modify-write).
	//
	// Encore does not generate this error code.
	FailedPrecondition ErrCode = 9

	// Aborted indicates the operation was aborted, typically due to a
	// concurrency issue such as a sequencer check failure or transaction abort.
	//
	// See the litmus test on FailedPrecondition for deciding between
	// FailedPrecondition, Aborted, and Unavailable.
	Aborted ErrCode = 10

	// OutOfRange indicates an operation was attempted past the valid range
	// (for example, seeking or reading past the end of a file).
	//
	// Unlike InvalidArgument, this error indicates a problem that may be
	// resolved if the system state changes. For example, a 32-bit file system
	// returns InvalidArgument if asked to read at an offset outside [0,2^32-1],
	// but returns OutOfRange if asked to read past the current file size.
	//
	// Where FailedPrecondition and OutOfRange overlap, prefer OutOfRange so
	// callers iterating through a range can easily detect completion.
	//
	// Encore does not generate this error code.
	OutOfRange ErrCode = 11

	// Unimplemented indicates the operation is not implemented or not
	// supported/enabled in this service.
	//
	// Encore generates this error code when an endpoint does not exist.
	Unimplemented ErrCode = 12

	// Internal indicates that an invariant expected by the underlying system
	// has been broken.
	//
	// Encore generates this error code in internal error conditions.
	Internal ErrCode = 13

	// Unavailable indicates the service is currently unavailable.
	// This is usually a transient condition and may be resolved by retrying
	// with backoff. Note that retrying non-idempotent operations is not always
	// safe.
	//
	// See the litmus test on FailedPrecondition for deciding between
	// FailedPrecondition, Aborted, and Unavailable.
	//
	// Encore generates this error code on abrupt shutdown of a server process
	// or network connection.
	Unavailable ErrCode = 14

	// DataLoss indicates unrecoverable data loss or corruption.
	//
	// Encore does not generate this error code.
	DataLoss ErrCode = 15

	// Unauthenticated indicates the request does not have valid
	// authentication credentials for the operation.
	//
	// Encore generates this error code when authentication metadata is invalid
	// or missing, and expects auth handlers to return errors with this code
	// when the auth token is invalid.
	Unauthenticated ErrCode = 16
)

// String returns the string representation of c.
//
//publicapigen:keep
func (c ErrCode) String() string {
	if c < 0 || int(c) >= len(codeNames) {
		return codeNames[Unknown]
	}
	return codeNames[c]
}

// HTTPStatus returns the HTTP status code corresponding to c, or 500 if c is
// unrecognized.
//
//publicapigen:keep
func (c ErrCode) HTTPStatus() int {
	if c < 0 || int(c) >= len(codeStatus) {
		return 500
	}
	return codeStatus[c]
}

//publicapigen:keep
func (c ErrCode) MarshalJSON() ([]byte, error) {
	s := c.String()
	return []byte("\"" + s + "\""), nil
}

//publicapigen:keep
var codeNames = [...]string{
	OK:                 "ok",
	Canceled:           "canceled",
	Unknown:            "unknown",
	InvalidArgument:    "invalid_argument",
	DeadlineExceeded:   "deadline_exceeded",
	NotFound:           "not_found",
	AlreadyExists:      "already_exists",
	PermissionDenied:   "permission_denied",
	ResourceExhausted:  "resource_exhausted",
	FailedPrecondition: "failed_precondition",
	Aborted:            "aborted",
	OutOfRange:         "out_of_range",
	Unimplemented:      "unimplemented",
	Internal:           "internal",
	Unavailable:        "unavailable",
	DataLoss:           "data_loss",
	Unauthenticated:    "unauthenticated",
}

//publicapigen:keep
var codeStatus = [...]int{
	OK:                 200,
	Canceled:           499,
	Unknown:            500,
	InvalidArgument:    400,
	DeadlineExceeded:   504,
	NotFound:           404,
	AlreadyExists:      409,
	PermissionDenied:   403,
	ResourceExhausted:  429,
	FailedPrecondition: 400,
	Aborted:            409,
	OutOfRange:         400,
	Unimplemented:      501,
	Internal:           500,
	Unavailable:        503,
	DataLoss:           500,
	Unauthenticated:    401,
}
