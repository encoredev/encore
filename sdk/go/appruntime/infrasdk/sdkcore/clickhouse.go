package sdkcore

/*
#include <stdlib.h>
#include "encore_sdk_core.h"
#include "trampolines.h"
*/
import "C"

import (
	"context"
	"encoding/binary"
	"errors"
	"unsafe"
)

// ClickHouse databases are queried through the core's clients, one HTTP
// request per call. Parameters, inserted rows, result rows, columns and
// summaries cross the boundary encoded, as the core's `ffi/clickhouse.rs`
// describes; the clickhouse package encodes and decodes them. These
// wrappers only carry the bytes. The calls that wait take a context, whose
// cancellation cancels them, and hold no thread meanwhile (see async.go).

// ClickHouseAccess is which of a database's users a call is made as.
type ClickHouseAccess C.int

const (
	ClickHouseRead  ClickHouseAccess = C.ENCORE_CLICKHOUSE_ACCESS_READ
	ClickHouseWrite ClickHouseAccess = C.ENCORE_CLICKHOUSE_ACCESS_WRITE
	ClickHouseAdmin ClickHouseAccess = C.ENCORE_CLICKHOUSE_ACCESS_ADMIN
)

// ClickHouseErrorKind is the kind of a failed ClickHouse call, as the core
// reports it.
type ClickHouseErrorKind int

const (
	ClickHouseServerError     ClickHouseErrorKind = C.ENCORE_CLICKHOUSE_SERVER_ERROR
	ClickHouseUnavailable     ClickHouseErrorKind = C.ENCORE_CLICKHOUSE_UNAVAILABLE
	ClickHouseCanceled        ClickHouseErrorKind = C.ENCORE_CLICKHOUSE_CANCELED
	ClickHouseDecode          ClickHouseErrorKind = C.ENCORE_CLICKHOUSE_DECODE
	ClickHouseInvalidArgument ClickHouseErrorKind = C.ENCORE_CLICKHOUSE_INVALID_ARGUMENT
)

// ClickHouseError is a ClickHouse call's failure. Code and Name are the
// server's exception code and its name, for a ClickHouseServerError.
type ClickHouseError struct {
	Kind    ClickHouseErrorKind
	Code    int32
	Name    string
	Message string
}

func (e *ClickHouseError) Error() string { return e.Message }

// chErr is the error of a call that returned status, with the message cErr
// and the server's error serverErr.
func chErr(status C.int, cErr *C.char, serverErr C.EncoreBuf) error {
	msg := goErr(cErr).Error()
	switch kind := ClickHouseErrorKind(status); kind {
	case ClickHouseServerError:
		e := &ClickHouseError{Kind: kind, Message: msg}
		if b := bufBytes(serverErr); len(b) >= 8 {
			e.Code = int32(binary.LittleEndian.Uint32(b))
			if n := int(binary.LittleEndian.Uint32(b[4:])); len(b) >= 8+n {
				e.Name = string(b[8 : 8+n])
			}
		}
		return e
	case ClickHouseUnavailable, ClickHouseCanceled, ClickHouseDecode, ClickHouseInvalidArgument:
		C.encore_buf_free(serverErr)
		return &ClickHouseError{Kind: kind, Message: msg}
	default:
		C.encore_buf_free(serverErr)
		return errors.New(msg)
	}
}

// chCancel is a cancel handle for a call that takes ctx, what cancels it,
// and what frees it once the call has completed; no handle if ctx is never
// done.
func chCancel(ctx context.Context) (*C.EncoreClickHouseCancel, func(), func()) {
	if ctx == nil || ctx.Done() == nil {
		return nil, nil, func() {}
	}
	c := C.encore_clickhouse_cancel_new()
	return c, func() { C.encore_clickhouse_cancel(c) }, func() { C.encore_clickhouse_cancel_free(c) }
}

// ClickHouseDB is a handle to a database in the core. The app's are never
// freed; a test's are, with Close.
type ClickHouseDB struct{ h *C.EncoreClickHouseDb }

// OpenClickHouse opens a handle to the named database. It doesn't connect.
// A database the runtime config lacks fails each call, saying why.
func OpenClickHouse(name string) (*ClickHouseDB, error) {
	rt := Get()
	cName, free := cString(name)
	defer free()
	var cErr *C.char
	h := C.encore_clickhouse_open(rt.h, cName, &cErr)
	if h == nil {
		return nil, goErr(cErr)
	}
	return &ClickHouseDB{h: h}, nil
}

// Close frees a handle TestClickHouse opened.
func (db *ClickHouseDB) Close() { C.encore_clickhouse_close(db.h) }

// ConnString is the URL to connect to the database with as access's user:
// http[s]://user:password@host:port/database.
func (db *ClickHouseDB) ConnString(access ClickHouseAccess) (string, error) {
	var out *C.char
	var cErr *C.char
	status := C.encore_clickhouse_conn_string(db.h, C.int(access), &out, &cErr)
	if status != C.ENCORE_OK {
		return "", chErr(status, cErr, C.EncoreBuf{})
	}
	return goStringFree(out), nil
}

// ClickHouseRequest is what a query or statement sends: its SQL, its
// parameters and settings, encoded, and its query id, or "" for one the
// server makes. Its span is a child of Parent (see SpanParent).
type ClickHouseRequest struct {
	Parent   []byte
	SQL      string
	Params   []byte
	Settings []byte
	QueryID  string
}

// Query runs a query as access's user and returns its rows and its
// columns, encoded.
func (db *ClickHouseDB) Query(ctx context.Context, access ClickHouseAccess, req ClickHouseRequest) (*ClickHouseRows, []byte, error) {
	cID, free := optCString(req.QueryID)
	defer free()
	sql := unsafe.StringData(req.SQL)
	k := newCall()
	defer k.release()
	cancel, cancelFn, freeCancel := chCancel(ctx)
	defer freeCancel()
	status := C.encore_clickhouse_query(db.h, C.int(access), ctxPtr(req.Parent), cancel,
		(*C.uint8_t)(unsafe.Pointer(sql)), C.size_t(len(req.SQL)),
		bytesPtr(req.Params), C.size_t(len(req.Params)),
		bytesPtr(req.Settings), C.size_t(len(req.Settings)),
		cID, (**C.EncoreClickHouseRows)(unsafe.Pointer(&k.out.ptr)), &k.out.desc,
		&k.out.server_err, &k.out.err, k.completion())
	if status = k.wait(ctx, status, cancelFn); status != C.ENCORE_OK {
		return nil, nil, chErr(status, k.out.err, k.out.server_err)
	}
	return &ClickHouseRows{h: (*C.EncoreClickHouseRows)(k.out.ptr)}, bufBytes(k.out.desc), nil
}

// Exec runs a statement as access's user, discarding any rows, and returns
// what the server reports it did, encoded.
func (db *ClickHouseDB) Exec(ctx context.Context, access ClickHouseAccess, req ClickHouseRequest) ([]byte, error) {
	cID, free := optCString(req.QueryID)
	defer free()
	sql := unsafe.StringData(req.SQL)
	k := newCall()
	defer k.release()
	cancel, cancelFn, freeCancel := chCancel(ctx)
	defer freeCancel()
	status := C.encore_clickhouse_exec(db.h, C.int(access), ctxPtr(req.Parent), cancel,
		(*C.uint8_t)(unsafe.Pointer(sql)), C.size_t(len(req.SQL)),
		bytesPtr(req.Params), C.size_t(len(req.Params)),
		bytesPtr(req.Settings), C.size_t(len(req.Settings)),
		cID, &k.out.reply, &k.out.server_err, &k.out.err, k.completion())
	if status = k.wait(ctx, status, cancelFn); status != C.ENCORE_OK {
		return nil, chErr(status, k.out.err, k.out.server_err)
	}
	return bufBytes(k.out.reply), nil
}

// Insert inserts rows, encoded, into table as access's user, with settings,
// encoded, and the query id queryID, or "" for one the server makes. It
// returns what the server reports it did, encoded. Its span is a child of
// parent.
func (db *ClickHouseDB) Insert(ctx context.Context, access ClickHouseAccess, parent []byte, table string, rows, settings []byte, queryID string) ([]byte, error) {
	cTable, freeTable := cString(table)
	defer freeTable()
	cID, free := optCString(queryID)
	defer free()
	k := newCall()
	defer k.release()
	cancel, cancelFn, freeCancel := chCancel(ctx)
	defer freeCancel()
	status := C.encore_clickhouse_insert(db.h, C.int(access), ctxPtr(parent), cancel, cTable,
		bytesPtr(rows), C.size_t(len(rows)),
		bytesPtr(settings), C.size_t(len(settings)),
		cID, &k.out.reply, &k.out.server_err, &k.out.err, k.completion())
	if status = k.wait(ctx, status, cancelFn); status != C.ENCORE_OK {
		return nil, chErr(status, k.out.err, k.out.server_err)
	}
	return bufBytes(k.out.reply), nil
}

// ClickHouseRows are the rows of a running query. Not for concurrent use.
type ClickHouseRows struct{ h *C.EncoreClickHouseRows }

// Next reads the next batch of rows, encoded. done is set with the last
// batch, which may hold rows.
func (r *ClickHouseRows) Next(ctx context.Context) (batch []byte, done bool, err error) {
	k := newCall()
	defer k.release()
	cancel, cancelFn, freeCancel := chCancel(ctx)
	defer freeCancel()
	status := C.encore_clickhouse_rows_next(r.h, cancel, &k.out.batch, &k.out.done,
		&k.out.server_err, &k.out.err, k.completion())
	if status = k.wait(ctx, status, cancelFn); status != C.ENCORE_OK {
		return nil, false, chErr(status, k.out.err, k.out.server_err)
	}
	return bufBytes(k.out.batch), bool(k.out.done), nil
}

// Free frees the rows, read to their end or not: a read's query stops on
// the server.
func (r *ClickHouseRows) Free() {
	if r.h != nil {
		C.encore_clickhouse_rows_free(r.h)
		r.h = nil
	}
}
