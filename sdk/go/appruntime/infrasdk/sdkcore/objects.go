package sdkcore

/*
#include "encore_sdk_core.h"
#include "trampolines.h"
*/
import "C"

import (
	"encoding/json/v2"
	"errors"
	"io"
	"time"
	"unsafe"
)

// Object-store outcomes that are normal (non-error) on the Rust side and are
// surfaced here as sentinel errors for callers to test with errors.Is.
var (
	ErrObjectNotFound     = errors.New("encore: object not found")
	ErrPreconditionFailed = errors.New("encore: object precondition failed")
	ErrObjectRetained     = errors.New("encore: object is retained")
	ErrInvalidArgument    = errors.New("encore: invalid argument")
)

// InvalidArgumentError is an argument the core refused, with its reason. It
// matches ErrInvalidArgument with errors.Is.
type InvalidArgumentError struct{ Msg string }

func (e *InvalidArgumentError) Error() string {
	if e.Msg == "" {
		return ErrInvalidArgument.Error()
	}
	return ErrInvalidArgument.Error() + ": " + e.Msg
}

func (e *InvalidArgumentError) Is(target error) bool { return target == ErrInvalidArgument }

// ObjectAttrs mirrors EncoreObjectAttrs with owned strings copied into Go memory.
// Strings are empty and times zero when absent.
type ObjectAttrs struct {
	Name               string
	Version            string
	Size               uint64
	ContentType        string
	ETag               string
	CacheControl       string
	ContentDisposition string
	Metadata           map[string]string // never nil
	LastModified       time.Time
	StorageClass       string // "" for a class Encore doesn't model
	RetainUntil        time.Time
}

// ListEntry is one object, or a common prefix, returned while listing a bucket.
type ListEntry struct {
	Name         string
	Size         uint64
	ETag         string
	LastModified time.Time // zero for a prefix, or if unknown
	IsPrefix     bool
}

// DownloadInfo is what a download's response says of the object being read.
// Strings are empty and the time zero when absent.
type DownloadInfo struct {
	// ETag and Version are the revision the bytes are of: what an IfMatch
	// precondition takes.
	ETag    string
	Version string
	// Size is the whole object's, also when a range is read.
	Size         uint64
	ContentType  string
	LastModified time.Time
}

// ObjectVersion is one stored version of an object.
type ObjectVersion struct {
	Name         string
	Version      string
	Size         uint64
	ETag         string
	Latest       bool
	LastModified time.Time
}

// Revision is the revision an IfMatch precondition names.
type Revision struct {
	ETag    string `json:"etag"`
	Version string `json:"version,omitempty"`
}

// UploadAttrs are the attributes an upload sets.
type UploadAttrs struct {
	ContentType        string            `json:"contentType,omitempty"`
	CacheControl       string            `json:"cacheControl,omitempty"`
	ContentDisposition string            `json:"contentDisposition,omitempty"`
	Metadata           map[string]string `json:"metadata,omitempty"`
}

// UploadOptions are UploadOpen's options, sent to the core as JSON.
type UploadOptions struct {
	UploadAttrs
	StorageClass string    `json:"storageClass,omitempty"`
	RetainUntil  time.Time `json:"-"`
	NotExists    bool      `json:"notExists,omitzero"`
	IfMatch      *Revision `json:"ifMatch,omitzero"`
}

// MarshalJSON adds the retain-until time as Unix milliseconds.
func (o UploadOptions) MarshalJSON() ([]byte, error) {
	type plain UploadOptions
	return json.Marshal(struct {
		plain
		RetainUntilMs *int64 `json:"retainUntilMs,omitzero"`
	}{plain(o), unixMsOrNil(o.RetainUntil)})
}

// UpdateAttrs are UpdateAttrs's attributes and options, sent to the core as
// JSON. A nil field is unchanged and "" clears it (a cleared ContentType is
// application/octet-stream); a non-nil Metadata
// replaces the whole map.
type UpdateAttrs struct {
	ContentType        *string           `json:"contentType,omitzero"`
	CacheControl       *string           `json:"cacheControl,omitzero"`
	ContentDisposition *string           `json:"contentDisposition,omitzero"`
	Metadata           map[string]string `json:"metadata,omitzero"`
	Version            string            `json:"version,omitempty"`
	IfMatch            *Revision         `json:"ifMatch,omitzero"`
}

// Bucket is an open handle to a configured object-storage bucket. Operations
// take parent, the wire context of the caller's span (see SpanParent), or nil.
type Bucket struct{ b *C.EncoreBucket }

// OpenBucket opens a handle to the named bucket. Free it with (*Bucket).Free.
func OpenBucket(name string) (*Bucket, error) {
	rt := Get()
	cName, free := cString(name)
	defer free()

	var cErr *C.char
	b := C.encore_objects_bucket(rt.h, cName, &cErr)
	if b == nil {
		return nil, goErr(cErr)
	}
	return &Bucket{b: b}, nil
}

// Free releases the bucket handle.
func (b *Bucket) Free() { C.encore_objects_bucket_free(b.b) }

func (b *Bucket) Exists(parent []byte, object, version string) (bool, error) {
	cObj, freeObj := cString(object)
	defer freeObj()
	cVer, freeVer := optCString(version)
	defer freeVer()

	k := newCall()
	defer k.release()
	rc := C.encore_objects_exists(b.b, ctxPtr(parent), cObj, cVer, &k.out.done, &k.out.err, k.completion())
	if rc = k.wait(nil, rc, nil); rc != C.ENCORE_OK {
		return false, objErr(rc, k.out.err)
	}
	return bool(k.out.done), nil
}

func (b *Bucket) Attrs(parent []byte, object, version string) (ObjectAttrs, error) {
	cObj, freeObj := cString(object)
	defer freeObj()
	cVer, freeVer := optCString(version)
	defer freeVer()

	k := newCall()
	defer k.release()
	rc := C.encore_objects_attrs(b.b, ctxPtr(parent), cObj, cVer, &k.out.attrs, &k.out.err, k.completion())
	if rc = k.wait(nil, rc, nil); rc != C.ENCORE_OK {
		return ObjectAttrs{}, objErr(rc, k.out.err)
	}
	return attrsToGo(k.out.attrs), nil
}

// Delete deletes an object. A non-nil ifMatch deletes it only if it is still
// that revision.
func (b *Bucket) Delete(parent []byte, object, version string, ifMatch *Revision) error {
	cObj, freeObj := cString(object)
	defer freeObj()
	cVer, freeVer := optCString(version)
	defer freeVer()
	var cETag, cMatchVer *C.char
	if ifMatch != nil {
		var freeETag, freeMatchVer func()
		cETag, freeETag = cString(ifMatch.ETag)
		defer freeETag()
		cMatchVer, freeMatchVer = optCString(ifMatch.Version)
		defer freeMatchVer()
	}

	k := newCall()
	defer k.release()
	rc := C.encore_objects_delete(b.b, ctxPtr(parent), cObj, cVer, cETag, cMatchVer, &k.out.err, k.completion())
	if rc = k.wait(nil, rc, nil); rc != C.ENCORE_OK {
		return objErr(rc, k.out.err)
	}
	return nil
}

func (b *Bucket) SignedUploadURL(parent []byte, object string, ttlSeconds uint64) (string, error) {
	return b.signedURL(parent, object, ttlSeconds, true)
}

func (b *Bucket) SignedDownloadURL(parent []byte, object string, ttlSeconds uint64) (string, error) {
	return b.signedURL(parent, object, ttlSeconds, false)
}

func (b *Bucket) signedURL(parent []byte, object string, ttlSeconds uint64, upload bool) (string, error) {
	cObj, freeObj := cString(object)
	defer freeObj()

	k := newCall()
	defer k.release()
	var rc C.int
	if upload {
		rc = C.encore_objects_signed_upload_url(b.b, ctxPtr(parent), cObj, C.uint64_t(ttlSeconds), &k.out.str, &k.out.err, k.completion())
	} else {
		rc = C.encore_objects_signed_download_url(b.b, ctxPtr(parent), cObj, C.uint64_t(ttlSeconds), &k.out.str, &k.out.err, k.completion())
	}
	if rc = k.wait(nil, rc, nil); rc != C.ENCORE_OK {
		return "", objErr(rc, k.out.err)
	}
	return goStringFree(k.out.str), nil
}

func (b *Bucket) PublicURL(object string) (string, error) {
	cObj, freeObj := cString(object)
	defer freeObj()

	var out *C.char
	var cErr *C.char
	rc := C.encore_objects_public_url(b.b, cObj, &out, &cErr)
	if rc != C.ENCORE_OK {
		return "", objErr(rc, cErr)
	}
	return goStringFree(out), nil
}

// ---------------------------------------------------------------------------
// Streaming upload.
// ---------------------------------------------------------------------------

// Uploader is a streaming upload handle. Write chunks, then Complete (or Abort),
// then Free.
type Uploader struct{ u *C.EncoreUploader }

func (b *Bucket) UploadOpen(parent []byte, object string, opts UploadOptions) (*Uploader, error) {
	cObj, freeObj := cString(object)
	defer freeObj()
	cOpts, freeOpts, err := jsonCString(opts)
	if err != nil {
		return nil, err
	}
	defer freeOpts()

	var cErr *C.char
	u := C.encore_objects_upload_open(b.b, ctxPtr(parent), cObj, cOpts, &cErr)
	if u == nil {
		return nil, goErr(cErr)
	}
	return &Uploader{u: u}, nil
}

func (u *Uploader) Write(p []byte) (int, error) {
	if len(p) == 0 {
		return 0, nil
	}
	k := newCall()
	defer k.release()
	rc := C.encore_objects_uploader_write(u.u, (*C.uint8_t)(unsafe.Pointer(&p[0])), C.size_t(len(p)), &k.out.err, k.completion())
	if rc = k.wait(nil, rc, nil); rc != C.ENCORE_OK {
		// A write that finds the upload ended reports why, as Complete does.
		return 0, objErr(rc, k.out.err)
	}
	return len(p), nil
}

func (u *Uploader) Complete() (ObjectAttrs, error) {
	k := newCall()
	defer k.release()
	rc := C.encore_objects_uploader_complete(u.u, &k.out.attrs, &k.out.err, k.completion())
	if rc = k.wait(nil, rc, nil); rc != C.ENCORE_OK {
		return ObjectAttrs{}, objErr(rc, k.out.err)
	}
	return attrsToGo(k.out.attrs), nil
}

func (u *Uploader) Abort() { C.encore_objects_uploader_abort(u.u) }

// Free frees the upload, aborting it if it has not completed. Freeing it
// again does nothing.
func (u *Uploader) Free() {
	if u.u != nil {
		C.encore_objects_uploader_free(u.u)
		u.u = nil
	}
}

// ---------------------------------------------------------------------------
// Download.
// ---------------------------------------------------------------------------

// Downloader is a download handle implementing io.Reader semantics
// (Read returns io.EOF at end of stream). Free it when done.
type Downloader struct {
	d *C.EncoreDownloader
	// chunk is the chunk Read reads from, the core's, from off on.
	chunk C.EncoreBuf
	off   int
	eof   bool
}

// DownloadOpen begins a download of an object. It returns once the provider
// has answered: with what it says of the object, and the handle its bytes are
// read from. A missing object is ErrObjectNotFound here.
//
// rangeOffset/rangeLength select a byte range: a negative rangeOffset reads the
// whole object, and a negative rangeLength reads to the end of the object. A
// rangeLast that is not negative reads the object's last so many bytes instead.
func (b *Bucket) DownloadOpen(parent []byte, object, version string, rangeOffset, rangeLength, rangeLast int64) (*Downloader, DownloadInfo, error) {
	cObj, freeObj := cString(object)
	defer freeObj()
	cVer, freeVer := optCString(version)
	defer freeVer()

	k := newCall()
	defer k.release()
	rc := C.encore_objects_download_open(b.b, ctxPtr(parent), cObj, cVer,
		C.int64_t(rangeOffset), C.int64_t(rangeLength), C.int64_t(rangeLast),
		&k.out.info, (**C.EncoreDownloader)(unsafe.Pointer(&k.out.ptr)), &k.out.err, k.completion())
	if rc = k.wait(nil, rc, nil); rc != C.ENCORE_OK {
		return nil, DownloadInfo{}, objErr(rc, k.out.err)
	}
	info := k.out.info
	defer C.encore_download_info_free(info)
	return &Downloader{d: (*C.EncoreDownloader)(k.out.ptr)}, DownloadInfo{
		ETag:         C.GoString(info.etag),
		Version:      C.GoString(info.version),
		Size:         uint64(info.size),
		ContentType:  C.GoString(info.content_type),
		LastModified: fromUnixMs(int64(info.last_modified_ms)),
	}, nil
}

func (d *Downloader) Read(p []byte) (int, error) {
	if len(p) == 0 {
		return 0, nil
	}
	for d.off == int(d.chunk.len) {
		if d.eof {
			return 0, io.EOF
		}
		if err := d.next(); err != nil {
			return 0, err
		}
	}
	n := copy(p, unsafe.Slice((*byte)(unsafe.Pointer(d.chunk.data)), int(d.chunk.len))[d.off:])
	d.off += n
	return n, nil
}

// next takes the next chunk from the core, freeing the one read.
func (d *Downloader) next() error {
	C.encore_buf_free(d.chunk)
	d.chunk, d.off = C.EncoreBuf{}, 0
	k := newCall()
	defer k.release()
	rc := C.encore_objects_downloader_next(d.d, &k.out.batch, &k.out.err, k.completion())
	if rc = k.wait(nil, rc, nil); rc != C.ENCORE_OK {
		d.eof = true
		return objErr(rc, k.out.err)
	}
	d.chunk = k.out.batch
	if d.chunk.len == 0 {
		d.eof = true
	}
	return nil
}

// Free frees the download. Freeing it again does nothing.
func (d *Downloader) Free() {
	if d.d != nil {
		C.encore_buf_free(d.chunk)
		d.chunk = C.EncoreBuf{}
		C.encore_objects_downloader_free(d.d)
		d.d = nil
	}
}

// ---------------------------------------------------------------------------
// Listing.
// ---------------------------------------------------------------------------

// Lister iterates a bucket's objects. Free it when done.
type Lister struct{ l *C.EncoreObjectLister }

// ListOpen begins listing objects. A non-empty delimiter groups the names
// that continue past it into common prefixes. A zero limit is unlimited.
func (b *Bucket) ListOpen(parent []byte, prefix, delimiter string, limit uint64) (*Lister, error) {
	cPrefix, freePrefix := optCString(prefix)
	defer freePrefix()
	cDelim, freeDelim := optCString(delimiter)
	defer freeDelim()

	var cErr *C.char
	l := C.encore_objects_list_open(b.b, ctxPtr(parent), cPrefix, cDelim, C.uint64_t(limit), &cErr)
	if l == nil {
		return nil, goErr(cErr)
	}
	return &Lister{l: l}, nil
}

// Next returns the next entry. ok is false at end of listing.
func (l *Lister) Next() (entry ListEntry, ok bool, err error) {
	k := newCall()
	defer k.release()
	rc := C.encore_objects_lister_next(l.l, &k.out.entry, &k.out.done, &k.out.err, k.completion())
	if rc = k.wait(nil, rc, nil); rc != C.ENCORE_OK {
		return ListEntry{}, false, objErr(rc, k.out.err)
	}
	if !bool(k.out.done) {
		return ListEntry{}, false, nil
	}
	out := k.out.entry
	defer C.encore_list_entry_free(out)
	return ListEntry{
		Name:         C.GoString(out.name),
		Size:         uint64(out.size),
		ETag:         C.GoString(out.etag),
		LastModified: fromUnixMs(int64(out.last_modified_ms)),
		IsPrefix:     bool(out.is_prefix),
	}, true, nil
}

func (l *Lister) Free() { C.encore_objects_lister_free(l.l) }

// VersionLister iterates the stored versions of a bucket's objects. Free it
// when done.
type VersionLister struct{ l *C.EncoreVersionLister }

// ListVersionsOpen begins listing versions, by name and then newest first. A
// zero limit is unlimited.
func (b *Bucket) ListVersionsOpen(parent []byte, prefix string, limit uint64) (*VersionLister, error) {
	cPrefix, freePrefix := optCString(prefix)
	defer freePrefix()

	var cErr *C.char
	l := C.encore_objects_list_versions_open(b.b, ctxPtr(parent), cPrefix, C.uint64_t(limit), &cErr)
	if l == nil {
		return nil, goErr(cErr)
	}
	return &VersionLister{l: l}, nil
}

// Next returns the next version. ok is false at the end.
func (l *VersionLister) Next() (v ObjectVersion, ok bool, err error) {
	k := newCall()
	defer k.release()
	rc := C.encore_objects_version_lister_next(l.l, &k.out.version, &k.out.done, &k.out.err, k.completion())
	if rc = k.wait(nil, rc, nil); rc != C.ENCORE_OK {
		return ObjectVersion{}, false, objErr(rc, k.out.err)
	}
	if !bool(k.out.done) {
		return ObjectVersion{}, false, nil
	}
	out := k.out.version
	defer C.encore_object_version_free(out)
	return ObjectVersion{
		Name:         C.GoString(out.name),
		Version:      C.GoString(out.version),
		Size:         uint64(out.size),
		ETag:         C.GoString(out.etag),
		Latest:       bool(out.latest),
		LastModified: fromUnixMs(int64(out.last_modified_ms)),
	}, true, nil
}

func (l *VersionLister) Free() { C.encore_objects_version_lister_free(l.l) }

// ---------------------------------------------------------------------------
// Attribute updates and retention.
// ---------------------------------------------------------------------------

// UpdateAttrs replaces some of an object's attributes.
func (b *Bucket) UpdateAttrs(parent []byte, object string, attrs UpdateAttrs) (ObjectAttrs, error) {
	cObj, freeObj := cString(object)
	defer freeObj()
	cAttrs, freeAttrs, err := jsonCString(attrs)
	if err != nil {
		return ObjectAttrs{}, err
	}
	defer freeAttrs()

	k := newCall()
	defer k.release()
	rc := C.encore_objects_update_attrs(b.b, ctxPtr(parent), cObj, cAttrs, &k.out.attrs, &k.out.err, k.completion())
	if rc = k.wait(nil, rc, nil); rc != C.ENCORE_OK {
		return ObjectAttrs{}, objErr(rc, k.out.err)
	}
	return attrsToGo(k.out.attrs), nil
}

// ExtendRetention keeps an object until at least until.
func (b *Bucket) ExtendRetention(parent []byte, object, version string, until time.Time) (ObjectAttrs, error) {
	cObj, freeObj := cString(object)
	defer freeObj()
	cVer, freeVer := optCString(version)
	defer freeVer()

	untilMs := int64(-1)
	if !until.IsZero() {
		untilMs = until.UnixMilli()
	}
	k := newCall()
	defer k.release()
	rc := C.encore_objects_extend_retention(b.b, ctxPtr(parent), cObj, cVer, C.int64_t(untilMs), &k.out.attrs, &k.out.err, k.completion())
	if rc = k.wait(nil, rc, nil); rc != C.ENCORE_OK {
		return ObjectAttrs{}, objErr(rc, k.out.err)
	}
	return attrsToGo(k.out.attrs), nil
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

func attrsToGo(a C.EncoreObjectAttrs) ObjectAttrs {
	defer C.encore_object_attrs_free(a)
	metadata := map[string]string{}
	if a.metadata_json != nil {
		// The core always writes an object of strings.
		_ = json.Unmarshal([]byte(C.GoString(a.metadata_json)), &metadata)
	}
	return ObjectAttrs{
		Name:               C.GoString(a.name),
		Version:            C.GoString(a.version),
		Size:               uint64(a.size),
		ContentType:        C.GoString(a.content_type),
		ETag:               C.GoString(a.etag),
		CacheControl:       C.GoString(a.cache_control),
		ContentDisposition: C.GoString(a.content_disposition),
		Metadata:           metadata,
		LastModified:       fromUnixMs(int64(a.last_modified_ms)),
		StorageClass:       C.GoString(a.storage_class),
		RetainUntil:        fromUnixMs(int64(a.retain_until_ms)),
	}
}

// fromUnixMs is the time of Unix milliseconds, or zero for a negative value
// (the core's "none").
func fromUnixMs(ms int64) time.Time {
	if ms < 0 {
		return time.Time{}
	}
	return time.UnixMilli(ms)
}

// unixMsOrNil is t as Unix milliseconds, or nil for the zero time.
func unixMsOrNil(t time.Time) *int64 {
	if t.IsZero() {
		return nil
	}
	ms := t.UnixMilli()
	return &ms
}

// jsonCString marshals v into a C string for the core's JSON options.
func jsonCString(v any) (*C.char, func(), error) {
	data, err := json.Marshal(v)
	if err != nil {
		return nil, nil, err
	}
	p, free := cString(string(data))
	return p, free, nil
}

// objErr maps object-op status codes to sentinel errors, falling back to the
// out_err string for genuine failures.
func objErr(rc C.int, cErr *C.char) error {
	switch rc {
	case C.ENCORE_OBJECT_NOT_FOUND:
		return ErrObjectNotFound
	case C.ENCORE_OBJECT_PRECONDITION_FAILED:
		return ErrPreconditionFailed
	case C.ENCORE_OBJECT_RETAINED:
		return ErrObjectRetained
	case C.ENCORE_OBJECT_INVALID_ARGUMENT:
		return &InvalidArgumentError{Msg: goStringFree(cErr)}
	default:
		return goErr(cErr)
	}
}

// optCString returns a C string for s, or NULL when s is empty (for optional
// string arguments like version/prefix/content-type).
func optCString(s string) (*C.char, func()) {
	if s == "" {
		return nil, func() {}
	}
	return cString(s)
}
