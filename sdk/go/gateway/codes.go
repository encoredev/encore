package gateway

// ErrCode is an Encore error code returned by [Reject]. Each code determines
// both the machine-readable error code sent to clients and the HTTP status
// code, matching framework.encore.dev/v2/errs.
type ErrCode string

const (
	Canceled           ErrCode = "canceled"            // 499
	Unknown            ErrCode = "unknown"             // 500
	InvalidArgument    ErrCode = "invalid_argument"    // 400
	DeadlineExceeded   ErrCode = "deadline_exceeded"   // 504
	NotFound           ErrCode = "not_found"           // 404
	AlreadyExists      ErrCode = "already_exists"      // 409
	PermissionDenied   ErrCode = "permission_denied"   // 403
	ResourceExhausted  ErrCode = "resource_exhausted"  // 429
	FailedPrecondition ErrCode = "failed_precondition" // 400
	Aborted            ErrCode = "aborted"             // 409
	OutOfRange         ErrCode = "out_of_range"        // 400
	Unimplemented      ErrCode = "unimplemented"       // 501
	Internal           ErrCode = "internal"            // 500
	Unavailable        ErrCode = "unavailable"         // 503
	DataLoss           ErrCode = "data_loss"           // 500
	Unauthenticated    ErrCode = "unauthenticated"     // 401
)

var codeStatus = map[ErrCode]int{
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

// HTTPStatus returns the HTTP status code for c, or 500 if c is unrecognized.
func (c ErrCode) HTTPStatus() int {
	if status, ok := codeStatus[c]; ok {
		return status
	}
	return 500
}

// String returns the wire representation of c, such as "unauthenticated".
func (c ErrCode) String() string { return string(c) }
