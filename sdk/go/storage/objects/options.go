package objects

import (
	"fmt"
	"time"

	"sdk.encore.dev/v2/storage/objects/internal/types"
)

// DownloadOption describes available options for the Download operation.
type DownloadOption interface {
	//publicapigen:keep
	downloadOption()

	applyDownload(*downloadOptions)
}

// WithVersion specifies that the operation should be performed
// against the provided version of the object.
func WithVersion(version string) withVersionOption {
	return withVersionOption{version: version}
}

//publicapigen:keep
type withVersionOption struct {
	version string
}

//publicapigen:keep
func (o withVersionOption) downloadOption() {}

//publicapigen:keep
func (o withVersionOption) removeOption() {}

//publicapigen:keep
func (o withVersionOption) attrsOption() {}

//publicapigen:keep
func (o withVersionOption) existsOption() {}

//publicapigen:keep
func (o withVersionOption) updateAttrsOption() {}

//publicapigen:keep
func (o withVersionOption) extendRetentionOption() {}

//publicapigen:keep
func (o withTTLOption) uploadURLOption() {}

//publicapigen:keep
func (o withTTLOption) downloadURLOption() {}

func (o withVersionOption) applyDownload(opts *downloadOptions)       { opts.version = o.version }
func (o withVersionOption) applyRemove(opts *removeOptions)           { opts.version = o.version }
func (o withVersionOption) applyAttrs(opts *attrsOptions)             { opts.version = o.version }
func (o withVersionOption) applyExists(opts *existsOptions)           { opts.version = o.version }
func (o withVersionOption) applyUpdateAttrs(opts *updateAttrsOptions) { opts.version = o.version }
func (o withVersionOption) applyExtendRetention(opts *extendRetentionOptions) {
	opts.version = o.version
}
func (o withTTLOption) applyUploadURL(opts *uploadURLOptions)     { opts.TTL = o.TTL }
func (o withTTLOption) applyDownloadURL(opts *downloadURLOptions) { opts.TTL = o.TTL }

// WithTTL sets the lifetime of a signed URL.
// The maximum value is seven days; the default is one hour.
func WithTTL(TTL time.Duration) withTTLOption {
	return withTTLOption{TTL: TTL}
}

//publicapigen:keep
type withTTLOption struct {
	TTL time.Duration
}

// WithRange downloads only the specified byte range of the object instead of
// the entire object.
//
// offset is the zero-based index of the first byte to read, and length is the
// number of bytes to read. A negative length reads to the end of the object
// (see also WithRangeFrom).
func WithRange(offset, length int64) withRangeOption {
	return withRangeOption{rng: types.ByteRange{Offset: offset, Length: length}}
}

// WithRangeFrom downloads the object starting at the given zero-based byte
// offset through to the end of the object.
func WithRangeFrom(offset int64) withRangeOption {
	return withRangeOption{rng: types.ByteRange{Offset: offset, Length: -1}}
}

// WithRangeLast downloads only the last n bytes of the object, or the entire
// object if it is smaller than n bytes. Use (*Reader).Size to determine the
// object's full size. A non-positive n fails with ErrInvalidArgument.
func WithRangeLast(n int64) withRangeOption {
	return withRangeOption{rng: types.ByteRange{Length: n, FromEnd: true}}
}

//publicapigen:keep
type withRangeOption struct {
	rng types.ByteRange
}

//publicapigen:keep
func (o withRangeOption) downloadOption() {}

func (o withRangeOption) applyDownload(opts *downloadOptions) {
	rng := o.rng
	opts.rng = &rng
}

//publicapigen:keep
type downloadOptions struct {
	version string
	rng     *types.ByteRange
}

// UploadOption describes available options for the Upload operation.
type UploadOption interface {
	uploadOption()

	applyUpload(*uploadOptions)
}

// WithPreconditions uploads an object only if the specified preconditions are
// met. A failed precondition returns ErrPreconditionFailed.
//
// To upload only over an unchanged revision, use (*Bucket).UploadIfMatch.
func WithPreconditions(pre Preconditions) withPreconditionsOption {
	return withPreconditionsOption{pre: pre}
}

// Preconditions defines the available preconditions for an upload.
type Preconditions struct {
	// NotExists requires that the object does not already exist before uploading.
	NotExists bool
}

//publicapigen:keep
type withPreconditionsOption struct {
	pre Preconditions
}

//publicapigen:keep
func (o withPreconditionsOption) uploadOption() {}

func (o withPreconditionsOption) applyUpload(opts *uploadOptions) {
	opts.pre = o.pre
}

// WithIfMatch restricts UpdateAttrs to succeed only if the object's revision
// still matches rev (from (*ObjectAttrs).Revision or (*Reader).Revision).
// Otherwise UpdateAttrs returns ErrPreconditionFailed. Passing a zero Revision
// returns ErrInvalidArgument.
//
// Matching compares object contents rather than metadata, so an earlier
// UpdateAttrs call does not invalidate a revision.
func WithIfMatch(rev Revision) withIfMatchOption {
	return withIfMatchOption{rev: rev}
}

//publicapigen:keep
type withIfMatchOption struct {
	rev Revision
}

//publicapigen:keep
func (o withIfMatchOption) updateAttrsOption() {}

func (o withIfMatchOption) applyUpdateAttrs(opts *updateAttrsOptions) {
	opts.ifMatch = o.rev
	opts.hasIfMatch = true
}

// revision converts rev for an if-match precondition, returning
// ErrInvalidArgument if rev is zero.
func revision(method string, rev Revision) (*types.Revision, error) {
	if rev.IsZero() {
		return nil, fmt.Errorf("%w: %s requires a non-zero revision", ErrInvalidArgument, method)
	}
	return &types.Revision{ETag: rev.etag, Version: rev.version}, nil
}

// UploadAttrs specifies additional object attributes to set during upload.
type UploadAttrs struct {
	// ContentType specifies the content type of the object.
	ContentType string

	// CacheControl is the Cache-Control header the object is served with
	// through signed download URLs and public URLs.
	CacheControl string

	// ContentDisposition is the Content-Disposition header the object is served with,
	// such as `attachment; filename="invoice.pdf"`.
	ContentDisposition string

	// Metadata is custom metadata to store with the object.
	// Keys must match [a-z0-9][a-z0-9_-]* and values must be printable ASCII.
	// Combined keys and values may be at most 8 KiB on GCS (GCP, Encore Cloud, and
	// locally) and 2 KiB on S3 and Cloudflare R2.
	Metadata map[string]string

	// StorageClass is the object's storage class. If empty, the bucket's default
	// storage class is used. Cannot be StorageAuto, and must be empty for buckets
	// using StorageAuto.
	StorageClass StorageClass

	// RetainUntil prevents the object from being removed or overwritten until this
	// time. Requires BucketConfig.ObjectRetention to be enabled on the bucket.
	// The zero time sets no per-object retention.
	RetainUntil time.Time
}

func (a UploadAttrs) toTypes() types.UploadAttrs {
	return types.UploadAttrs{
		ContentType:        a.ContentType,
		CacheControl:       a.CacheControl,
		ContentDisposition: a.ContentDisposition,
		Metadata:           a.Metadata,
		StorageClass:       string(a.StorageClass),
		RetainUntil:        a.RetainUntil,
	}
}

// WithUploadAttrs sets additional object attributes during upload.
func WithUploadAttrs(attrs UploadAttrs) withUploadAttrsOption {
	return withUploadAttrsOption{attrs: attrs}
}

//publicapigen:keep
type withUploadAttrsOption struct {
	attrs UploadAttrs
}

//publicapigen:keep
func (o withUploadAttrsOption) uploadOption() {}

func (o withUploadAttrsOption) applyUpload(opts *uploadOptions) {
	opts.attrs = o.attrs
}

type uploadOptions struct {
	attrs UploadAttrs
	pre   Preconditions

	// Set by UploadIfMatch.
	ifMatch *types.Revision
}

// UpdateAttrsOption describes available options for UpdateAttrs:
// WithVersion and WithIfMatch.
type UpdateAttrsOption interface {
	//publicapigen:keep
	updateAttrsOption()

	applyUpdateAttrs(*updateAttrsOptions)
}

type updateAttrsOptions struct {
	version    string
	ifMatch    Revision
	hasIfMatch bool
}

// ExtendRetentionOption describes available options for ExtendRetention:
// WithVersion.
type ExtendRetentionOption interface {
	//publicapigen:keep
	extendRetentionOption()

	applyExtendRetention(*extendRetentionOptions)
}

type extendRetentionOptions struct {
	version string
}

// ListOption describes available options for the List operation.
type ListOption interface {
	//publicapigen:keep
	listOption()

	applyList(*listOptions)
}

type listOptions struct{}

// RemoveOption describes available options for Remove: WithVersion.
type RemoveOption interface {
	//publicapigen:keep
	removeOption()

	applyRemove(*removeOptions)
}

type removeOptions struct {
	version string
}

// AttrsOption describes available options for the Attrs operation.
type AttrsOption interface {
	//publicapigen:keep
	attrsOption()

	applyAttrs(*attrsOptions)
}

type attrsOptions struct {
	version string
}

// UploadURLOption describes available options for the SignedUploadURL operation.
type UploadURLOption interface {
	//publicapigen:keep
	uploadURLOption()

	applyUploadURL(*uploadURLOptions)
}

type uploadURLOptions struct {
	TTL time.Duration
}

// DownloadURLOption describes available options for the SignedDownloadURL operation.
type DownloadURLOption interface {
	//publicapigen:keep
	downloadURLOption()

	applyDownloadURL(*downloadURLOptions)
}

type downloadURLOptions struct {
	TTL time.Duration
}

// ExistsOption describes available options for the Exists operation.
type ExistsOption interface {
	//publicapigen:keep
	existsOption()

	applyExists(*existsOptions)
}

type existsOptions struct {
	version string
}

// PublicURLOption describes available options for the PublicURL operation.
type PublicURLOption interface {
	//publicapigen:keep
	publicURLOption()

	applyPublicURL(*publicURLOptions)
}

// No options yet
type publicURLOptions struct{}
