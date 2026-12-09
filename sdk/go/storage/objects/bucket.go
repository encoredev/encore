package objects

import (
	"context"
	"errors"
	"fmt"
	"io"
	"iter"
	"net/url"
	"time"

	"sdk.encore.dev/v2/storage/objects/internal/types"
)

// Bucket represents an object storage bucket containing a set of files.
//
// See NewBucket for more information on how to declare a Bucket.
type Bucket struct {
	impl types.BucketImpl
	name string
}

// BucketConfig is the configuration for a Bucket.
type BucketConfig struct {
	// Public makes objects in the bucket publicly accessible via CDN.
	Public bool

	// Versioned enables object versioning so updates keep previous versions
	// instead of overwriting them.
	Versioned bool

	// StorageClass is the default storage class for uploads that do not specify one.
	// The zero value defaults to StorageStandard.
	//
	// StorageAuto lets the provider move objects between classes based on access
	// frequency. A bucket using StorageAuto cannot define lifecycle transitions,
	// and uploads to it cannot specify a storage class.
	StorageClass StorageClass

	// Lifecycle defines rules that delete objects or move them to colder storage
	// classes as they age. Rules also apply to objects already in the bucket.
	//
	// Values must be constants so Encore can read them at build time.
	Lifecycle []LifecycleRule

	// Retention retains every object for at least Retention.Days days after it is
	// written. On GCP, Encore Cloud, and Cloudflare R2, deleting or overwriting an
	// object within this period fails with ErrObjectRetained. On AWS, the operation
	// succeeds while Object Lock keeps the retained version underneath.
	Retention Retention

	// ObjectRetention allows uploads to set per-object retention times using
	// UploadAttrs.RetainUntil and (*Bucket).ExtendRetention.
	// On GCP, this setting cannot be disabled once the bucket has been deployed with it.
	ObjectRetention bool

	// Tags classify the bucket for policies using key-value pairs such as
	// {"data": "pci"}. Keys and values may contain lowercase letters, digits, "_",
	// and "-", up to 63 characters, and keys must start with a letter. Keys
	// starting with "encore" are reserved for Encore. A bucket may have at most 32
	// tags. Encore reads tags from source code, so the map must be a literal of
	// string literals; tags are not visible to the running application.
	Tags map[string]string
}

// StorageClass specifies the storage class for an object, based on how often it is read.
//
// Providers that do not support a class fall back to the next more frequently
// accessed class. For example, Cloudflare R2 has no cold class, so StorageCold
// maps to R2's infrequent access class.
type StorageClass string

const (
	// StorageStandard is for frequently read objects, with no retrieval fee.
	StorageStandard StorageClass = "standard"

	// StorageInfrequent is for objects read about once a month or less.
	// Objects are billed for at least 30 days and reads incur a retrieval fee
	// (GCS Nearline, S3 Standard-IA).
	StorageInfrequent StorageClass = "infrequent"

	// StorageCold is for objects read about once a quarter or less.
	// Objects are billed for at least 90 days and reads incur a higher retrieval fee
	// (GCS Coldline, S3 Glacier Instant Retrieval).
	StorageCold StorageClass = "cold"

	// StorageAuto lets the provider move objects between classes automatically
	// based on access frequency (GCS Autoclass, S3 Intelligent-Tiering). It can
	// only be set on a bucket, not on individual uploads.
	StorageAuto StorageClass = "auto"
)

// checkObjectClass reports an error for an unrecognized storage class. The core
// runtime separately rejects StorageAuto on individual objects.
func (c StorageClass) checkObjectClass() error {
	switch c {
	case "", StorageStandard, StorageInfrequent, StorageCold, StorageAuto:
		return nil
	default:
		return fmt.Errorf("%w: unknown storage class %q", ErrInvalidArgument, c)
	}
}

// LifecycleRule specifies an optional prefix filter and one or more lifecycle actions.
// Day counts are measured from when an object was written, or for noncurrent
// fields, from when it was replaced or removed. Zero fields are ignored.
//
// Day and version counts must be whole numbers between 1 and 36500, and a bucket
// may have at most 100 rules. Providers apply rules asynchronously, typically
// within a day.
type LifecycleRule struct {
	// Prefix restricts the rule to objects whose names start with this prefix.
	// If empty, the rule applies to all objects.
	Prefix string

	// MoveToInfrequentAfterDays transitions objects to StorageInfrequent this
	// many days after creation. Must be at least 30. S3 does not transition
	// objects smaller than 128 KiB.
	MoveToInfrequentAfterDays int

	// MoveToColdAfterDays transitions objects to StorageCold this many days after
	// creation. When combined with MoveToInfrequentAfterDays, it must be at least
	// 30 days later.
	MoveToColdAfterDays int

	// DeleteAfterDays deletes objects this many days after creation. Must be
	// greater than any transition days in the same rule. In a versioned bucket,
	// the object becomes a noncurrent version, just as with Remove.
	DeleteAfterDays int

	// DeleteNoncurrentAfterDays deletes noncurrent versions in a versioned bucket
	// this many days after they were replaced or removed.
	DeleteNoncurrentAfterDays int

	// KeepNoncurrentVersions retains the newest N noncurrent versions in a
	// versioned bucket. When set without DeleteNoncurrentAfterDays, older
	// noncurrent versions beyond the newest N are deleted.
	KeepNoncurrentVersions int
}

// Retention configures a bucket's retention period.
type Retention struct {
	// Days is the number of days to retain every object after it is written
	// (1 to 36500). Zero disables retention.
	Days int
}

func newBucket(name string) *Bucket {
	// The core resolves the bucket, its provider and its credentials, and
	// addresses objects by their logical names.
	return &Bucket{impl: newCoreBucket(name), name: name}
}

// Upload starts uploading an object to the bucket.
//
// The returned writer must be closed without error for the upload to complete.
// To abort the upload, call (*Writer).Abort or cancel ctx.
// After Close returns nil, (*Writer).Attrs returns the uploaded object's attributes.
func (b *Bucket) Upload(ctx context.Context, object string, options ...UploadOption) *Writer {
	var opt uploadOptions
	for _, o := range options {
		o.applyUpload(&opt)
	}

	w := &Writer{
		bkt: b,
		ctx: ctx,
		obj: object,
		opt: opt,
	}

	return w
}

// UploadIfMatch uploads an object only if its current revision still matches rev
// (from (*ObjectAttrs).Revision or (*Reader).Revision). Passing a zero Revision
// fails with ErrInvalidArgument. It accepts the same options as Upload except
// WithPreconditions(Preconditions{NotExists: true}), which causes Close to return
// ErrInvalidArgument.
//
// If the object has changed or no longer exists, Close returns
// ErrPreconditionFailed. Matching compares object contents rather than metadata,
// so UpdateAttrs does not invalidate a revision. On GCS every write produces a
// new revision; on S3 rewriting identical bytes in a single part preserves the
// ETag, so the match still succeeds.
//
// On AWS, conditional writes also require read access to the object, which
// Encore automatically grants to services that call UploadIfMatch.
func (b *Bucket) UploadIfMatch(ctx context.Context, object string, rev Revision, options ...UploadOption) *Writer {
	w := b.Upload(ctx, object, options...)
	w.opt.ifMatch, w.err = revision("UploadIfMatch", rev)
	if w.err == nil && w.opt.pre.NotExists {
		w.err = fmt.Errorf("%w: UploadIfMatch cannot be used with Preconditions.NotExists", ErrInvalidArgument)
	}
	return w
}

// PublicURL returns the public URL for accessing an object in the bucket.
//
// It panics if the bucket is not public. Encore's static analysis prevents
// calling PublicURL on non-public buckets.
func (b *Bucket) PublicURL(object string, options ...PublicURLOption) *url.URL {
	raw, err := b.impl.PublicURL(b.toCloudObject(object))
	if err != nil {
		panic("objects: no public URL for bucket " + b.name + ": " + err.Error())
	}
	u, err := url.Parse(raw)
	if err != nil {
		panic("objects: invalid public URL for bucket " + b.name + ": " + err.Error())
	}
	return u
}

// Writer is the writer for an object being uploaded to a bucket.
type Writer struct {
	bkt *Bucket

	ctx context.Context
	obj string

	opt uploadOptions
	err error // an invalid argument found before the upload began

	// Initialized on first write
	u types.Uploader

	// Set once Close succeeds.
	attrs *ObjectAttrs
}

// Write writes data to the object being uploaded.
func (w *Writer) Write(p []byte) (int, error) {
	u := w.initUpload()
	return u.Write(p)
}

// Abort aborts the upload.
func (w *Writer) Abort(err error) {
	if err == nil {
		err = errors.New("upload aborted")
	}
	u := w.initUpload()
	u.Abort(err)
}

// Close closes the upload, completing it if no errors occurred.
func (w *Writer) Close() error {
	u := w.initUpload()
	attrs, err := u.Complete()
	if err == nil && attrs != nil {
		w.attrs = w.bkt.mapAttrs(attrs)
	}
	return err
}

// Attrs returns the attributes of the uploaded object (including its version,
// ETag, and size) without making an additional request. It returns nil until
// Close succeeds, and remains nil if the upload fails.
//
// For providers whose upload response omits some attributes (such as S3 and R2),
// missing fields are populated from the upload request: LastModified reflects
// the local completion time, and ContentType is empty if none was set. Call
// (*Bucket).Attrs to read the stored attributes from the provider.
func (w *Writer) Attrs() *ObjectAttrs {
	return w.attrs
}

func (w *Writer) initUpload() types.Uploader {
	if w.u == nil {
		var (
			u   types.Uploader
			err = w.err
		)
		if err == nil {
			err = w.opt.attrs.StorageClass.checkObjectClass()
		}
		if err == nil {
			u, err = w.bkt.impl.Upload(types.UploadData{
				Ctx:    w.ctx,
				Object: w.bkt.toCloudObject(w.obj),
				Attrs:  w.opt.attrs.toTypes(),
				Pre:    types.Preconditions{NotExists: w.opt.pre.NotExists, IfMatch: w.opt.ifMatch},
			})
		}
		if err != nil {
			w.u = &errUploader{err: err}
		} else {
			w.u = u
		}
	}

	return w.u
}

type errUploader struct {
	err error
}

func (e *errUploader) Write(p []byte) (int, error) {
	return 0, e.err
}
func (e *errUploader) Abort(err error) {}
func (e *errUploader) Complete() (*types.ObjectAttrs, error) {
	return nil, e.err
}

var _ types.Uploader = &errUploader{}

// Download starts downloading an object from the bucket and returns immediately.
// Methods on the returned *Reader wait for the provider's response before
// reporting object metadata (Revision, Size, ContentType, LastModified) or
// streaming bytes as they arrive.
//
// Errors are reported by methods on *Reader. Call (*Reader).Err to wait for the
// provider's response and check for errors before reading. If the object does not
// exist, errors.Is(err, ErrObjectNotFound) reports true.
//
// Use WithRange, WithRangeFrom, or WithRangeLast to download only part of an
// object.
//
// The caller must close the returned *Reader. Closing it before reaching the end
// cancels the remaining download.
func (b *Bucket) Download(ctx context.Context, object string, options ...DownloadOption) *Reader {
	var opt downloadOptions
	for _, o := range options {
		o.applyDownload(&opt)
	}

	// A negative offset or an empty range can't be expressed as a byte range,
	// so reject it here instead of spending a round trip to learn that.
	if r := opt.rng; r != nil {
		if (r.FromEnd && r.Length <= 0) || (!r.FromEnd && (r.Offset < 0 || r.Length == 0)) {
			return &Reader{err: types.ErrInvalidArgument}
		}
	}

	data := types.DownloadData{
		Ctx:     ctx,
		Object:  b.toCloudObject(object),
		Version: opt.version,
		Range:   opt.rng,
	}
	r := &Reader{answered: make(chan struct{})}
	go func() {
		defer close(r.answered)
		r.r, r.info, r.err = b.impl.Download(data)
	}()
	return r
}

// Reader reads an object being downloaded from a bucket.
//
// Its methods block until the provider responds to the download request.
// Like any io.Reader, a Reader is not safe for concurrent use by multiple
// goroutines.
type Reader struct {
	// answered is closed once the provider has answered, or the download has
	// failed: r, info and err are set by then. Nil for a download that was
	// refused before any request.
	answered chan struct{}

	err       error // any error encountered
	r         types.Downloader
	info      *types.DownloadInfo // nil if the download failed
	totalRead uint64
}

// wait blocks until the provider has answered.
func (r *Reader) wait() {
	if r.answered != nil {
		<-r.answered
	}
}

// Revision returns the revision of the object being read, which can be passed
// to UploadIfMatch, RemoveIfMatch, or WithIfMatch to perform conditional
// operations against these exact bytes without a race between Attrs and Download.
//
// Returns the zero Revision if the download failed.
func (r *Reader) Revision() Revision {
	r.wait()
	if r.info == nil {
		return Revision{}
	}
	return Revision{etag: r.info.Revision.ETag, version: r.info.Revision.Version}
}

// Size returns the total size of the object in bytes, even when reading a byte
// range. Returns 0 if the download failed.
func (r *Reader) Size() int64 {
	r.wait()
	if r.info == nil {
		return 0
	}
	return r.info.Size
}

// ContentType returns the content type of the object, if it has one.
func (r *Reader) ContentType() string {
	r.wait()
	if r.info == nil {
		return ""
	}
	return r.info.ContentType
}

// LastModified returns when the object was last modified, as reported by the
// download response. Returns the zero time if unknown or if the download failed.
func (r *Reader) LastModified() time.Time {
	r.wait()
	if r.info == nil {
		return time.Time{}
	}
	return r.info.LastModified
}

// Err returns any error encountered while opening or reading the object.
// If called before the first Read, it waits for the provider's response so
// callers can check whether the object exists without reading.
func (r *Reader) Err() error {
	r.wait()
	return r.err
}

// Read reads data from the object being downloaded.
func (r *Reader) Read(p []byte) (int, error) {
	r.wait()
	if r.err != nil {
		return 0, r.err
	}

	n, err := r.r.Read(p)
	r.err = err
	r.totalRead += uint64(n)
	return n, err
}

// Close closes the reader and releases its resources. If called before the
// provider responds, it waits for the response and then cancels the download.
// Close returns nil after reading to EOF, or the read error if reading failed.
func (r *Reader) Close() error {
	defer r.completeTrace()
	r.wait()
	if r.r == nil {
		// The download never started: there is nothing to release.
		return r.err
	}

	// Released however the reads ended, not only when none failed.
	err := r.r.Close()
	if r.err == nil {
		r.err = err
	} else if r.err != io.EOF {
		return r.err
	}
	return err
}

func (r *Reader) completeTrace() {
	// if r.traceCompleted {
	// 	return
	// }
}

// Query describes the set of objects to query for using List.
type Query struct {
	// Prefix restricts results to objects whose names start with this prefix.
	Prefix string

	// Limit is the maximum number of entries to return. Zero means no limit.
	// When Delimiter is set, common prefixes count toward the limit.
	Limit int64

	// Delimiter groups object names containing the delimiter after Prefix into a
	// single common-prefix entry with IsPrefix set. Typically "/" to list one
	// level of a folder-like hierarchy. Not supported by ListVersions.
	Delimiter string
}

func (b *Bucket) mapQuery(ctx context.Context, q *Query) types.ListData {
	if q == nil {
		q = &Query{}
	}
	return types.ListData{
		Ctx:       ctx,
		Prefix:    q.Prefix,
		Delimiter: q.Delimiter,
		Limit:     ptrOrNil(q.Limit),
	}
}

// Revision identifies a specific revision of an object for conditional
// operations (UploadIfMatch, RemoveIfMatch, and WithIfMatch). Obtain a Revision
// from (*ObjectAttrs).Revision or (*Reader).Revision.
//
// Revisions are opaque because providers identify them differently. Compare two
// revisions with Equal; the zero Revision represents no revision.
type Revision struct {
	etag    string
	version string

	// Not comparable with ==: one revision can be worded in two ways.
	_ [0]func()
}

// IsZero reports whether r is the zero Revision.
func (r Revision) IsZero() bool {
	return r.etag == "" && r.version == ""
}

// Equal reports whether r and other identify the same revision of an object.
// The zero Revision equals only itself.
func (r Revision) Equal(other Revision) bool {
	// By version where both have one: a provider that versions every write
	// may word one revision's ETag differently in an object's attributes and
	// with a download. By ETag otherwise.
	if r.version != "" && other.version != "" {
		return r.version == other.version
	}
	return r.etag == other.etag && r.IsZero() == other.IsZero()
}

// ObjectAttrs describes the attributes of an object.
type ObjectAttrs struct {
	// Name is the name of the object.
	Name string

	// Version is the version of the object, if bucket versioning is enabled.
	Version string

	// ContentType is the content type of the object, if set during upload.
	ContentType string

	// Size is the size of the object in bytes.
	Size int64

	// ETag is the computed ETag of the object.
	ETag string

	// CacheControl is the Cache-Control header the object is served with, if set.
	CacheControl string

	// ContentDisposition is the Content-Disposition header the object is served with, if set.
	ContentDisposition string

	// Metadata is the object's custom metadata. Never nil.
	Metadata map[string]string

	// LastModified is when this version of the object was written, or the zero time if unknown.
	LastModified time.Time

	// StorageClass is the object's storage class. For buckets using StorageAuto,
	// every object reports StorageAuto. Empty if the object has a provider-specific
	// class set outside Encore.
	StorageClass StorageClass

	// RetainUntil is the object's per-object retention timestamp, or the zero time if none is set.
	RetainUntil time.Time
}

// Revision returns the Revision for these attributes, for use with
// UploadIfMatch, RemoveIfMatch, and WithIfMatch. Returns the zero Revision if a is nil.
func (a *ObjectAttrs) Revision() Revision {
	if a == nil {
		return Revision{}
	}
	return Revision{etag: a.ETag, version: a.Version}
}

func (b *Bucket) mapAttrs(attrs *types.ObjectAttrs) *ObjectAttrs {
	metadata := attrs.Metadata
	if metadata == nil {
		metadata = map[string]string{}
	}
	return &ObjectAttrs{
		Name:               b.fromCloudObject(attrs.Object),
		Version:            attrs.Version,
		ContentType:        attrs.ContentType,
		Size:               attrs.Size,
		ETag:               attrs.ETag,
		CacheControl:       attrs.CacheControl,
		ContentDisposition: attrs.ContentDisposition,
		Metadata:           metadata,
		LastModified:       attrs.LastModified,
		StorageClass:       StorageClass(attrs.StorageClass),
		RetainUntil:        attrs.RetainUntil,
	}
}

// ListEntry describes an object or common prefix returned by List.
type ListEntry struct {
	// Name is the object name, or the common prefix ending with Query.Delimiter
	// when IsPrefix is true.
	Name string
	// Size is the object size in bytes, or 0 for a common prefix.
	Size int64
	// ETag is the computed ETag of the object, or empty for a common prefix.
	ETag string
	// LastModified is when the object was written, or the zero time if unknown
	// or for a common prefix.
	LastModified time.Time
	// IsPrefix reports whether this entry is a common prefix grouped by Query.Delimiter.
	IsPrefix bool
}

func (b *Bucket) mapListEntry(entry *types.ListEntry) *ListEntry {
	return &ListEntry{
		Name:         b.fromCloudObject(entry.Object),
		Size:         entry.Size,
		ETag:         entry.ETag,
		LastModified: entry.LastModified,
		IsPrefix:     entry.IsPrefix,
	}
}

// ObjectVersion describes a stored version of an object returned by ListVersions.
type ObjectVersion struct {
	// Name is the name of the object.
	Name string

	// Version is the version identifier. Empty for objects in an unversioned S3 bucket.
	Version string

	// Size is the size of this version in bytes.
	Size int64

	// ETag is the computed ETag of this version.
	ETag string

	// Latest reports whether this is the object's current live version.
	// Removed objects have no latest version.
	Latest bool

	// LastModified is when this version was written, or the zero time if unknown.
	LastModified time.Time
}

func (b *Bucket) mapVersion(v *types.ObjectVersion) *ObjectVersion {
	return &ObjectVersion{
		Name:         b.fromCloudObject(v.Object),
		Version:      v.Version,
		Size:         v.Size,
		ETag:         v.ETag,
		Latest:       v.Latest,
		LastModified: v.LastModified,
	}
}

// SignedUploadURL holds a signed URL for uploading an object directly to storage.
type SignedUploadURL struct {
	// URL is the signed upload URL.
	URL string
}

// SignedDownloadURL holds a signed URL for downloading an object directly from storage.
type SignedDownloadURL struct {
	// URL is the signed download URL.
	URL string
}

// List lists objects in the bucket.
func (b *Bucket) List(ctx context.Context, query *Query, options ...ListOption) iter.Seq2[*ListEntry, error] {
	return func(yield func(*ListEntry, error) bool) {
		// Tracing state
		// var (
		// 	listErr  error
		// 	observed uint64
		// 	hasMore  bool
		// )

		iter := b.impl.List(b.mapQuery(ctx, query))
		for entry, err := range iter {
			if err != nil {
				// listErr = err
				if !yield(nil, err) {
					return
				}
				continue
			}

			// observed++
			if !yield(b.mapListEntry(entry), nil) {
				// Consumer didn't want any more entries; set hasMore = true
				// hasMore = true
				return
			}
		}
	}
}

// ListVersions lists the stored versions of objects in the bucket, ordered by
// name and then newest first. Query.Limit counts individual versions.
//
// An unversioned bucket lists one latest version per object. Removed objects
// have no latest version.
func (b *Bucket) ListVersions(ctx context.Context, query *Query, options ...ListOption) iter.Seq2[*ObjectVersion, error] {
	return func(yield func(*ObjectVersion, error) bool) {
		data := b.mapQuery(ctx, query)
		if data.Delimiter != "" {
			yield(nil, fmt.Errorf("%w: ListVersions does not support a delimiter", ErrInvalidArgument))
			return
		}
		for v, err := range b.impl.ListVersions(data) {
			if err != nil {
				if !yield(nil, err) {
					return
				}
				continue
			}
			if !yield(b.mapVersion(v), nil) {
				return
			}
		}
	}
}

// Remove removes an object from the bucket.
//
// To remove an object only if it has not changed, use RemoveIfMatch.
//
// Within a retention period, Remove returns ErrObjectRetained on GCP, Encore
// Cloud, and Cloudflare R2. On AWS it succeeds while the retained version
// remains underneath.
func (b *Bucket) Remove(ctx context.Context, object string, options ...RemoveOption) error {
	var opts removeOptions
	for _, o := range options {
		o.applyRemove(&opts)
	}

	var removeErr error

	removeErr = b.impl.Remove(types.RemoveData{
		Ctx:     ctx,
		Object:  b.toCloudObject(object),
		Version: opts.version,
	})

	return removeErr
}

// RemoveIfMatch removes the current version of an object only if its revision
// still matches rev (from (*ObjectAttrs).Revision or (*Reader).Revision). If the
// object has changed or no longer exists, it returns ErrPreconditionFailed.
// Passing a zero Revision returns ErrInvalidArgument. Matching compares object
// contents rather than metadata, so UpdateAttrs does not invalidate a revision.
//
// Cloudflare R2 does not support conditional deletes and returns
// ErrInvalidArgument. On AWS, conditional deletes also require read access to
// the object, which Encore automatically grants to services that call
// RemoveIfMatch.
func (b *Bucket) RemoveIfMatch(ctx context.Context, object string, rev Revision) error {
	ifMatch, err := revision("RemoveIfMatch", rev)
	if err != nil {
		return err
	}
	return b.impl.Remove(types.RemoveData{
		Ctx:     ctx,
		Object:  b.toCloudObject(object),
		IfMatch: ifMatch,
	})
}

// UpdateAttrs specifies the attribute changes to apply in (*Bucket).UpdateAttrs.
type UpdateAttrs struct {
	// Nil fields are left unchanged; an empty string clears the attribute.
	// Clearing ContentType sets it to "application/octet-stream", since S3 requires
	// every object to have a content type.
	ContentType, CacheControl, ContentDisposition *string

	// Metadata replaces the object's entire metadata map. An empty map clears it;
	// nil leaves it unchanged.
	Metadata map[string]string
}

// UpdateAttrs updates selected attributes of an object and returns the updated
// attributes.
//
// It accepts WithVersion and WithIfMatch (to update only if the object still
// matches a given revision). Storage class cannot be changed after upload.
//
// On S3, updating attributes copies the object onto itself, which creates a new
// version in a versioned bucket (reflected in the returned attributes) and resets
// the object's age for lifecycle rules.
func (b *Bucket) UpdateAttrs(ctx context.Context, object string, attrs UpdateAttrs, options ...UpdateAttrsOption) (*ObjectAttrs, error) {
	var opt updateAttrsOptions
	for _, o := range options {
		o.applyUpdateAttrs(&opt)
	}
	var ifMatch *types.Revision
	if opt.hasIfMatch {
		var err error
		if ifMatch, err = revision("WithIfMatch", opt.ifMatch); err != nil {
			return nil, err
		}
	}
	res, err := b.impl.UpdateAttrs(types.UpdateAttrsData{
		Ctx:                ctx,
		Object:             b.toCloudObject(object),
		ContentType:        attrs.ContentType,
		CacheControl:       attrs.CacheControl,
		ContentDisposition: attrs.ContentDisposition,
		Metadata:           attrs.Metadata,
		Version:            opt.version,
		IfMatch:            ifMatch,
	})
	if err != nil {
		return nil, err
	}
	return b.mapAttrs(res), nil
}

// ExtendRetention extends an object's retention period to at least until and
// returns the updated attributes. The bucket must have
// BucketConfig.ObjectRetention enabled.
//
// Retention can only be extended; passing a time earlier than the object's
// current retain-until time returns ErrInvalidArgument. Accepts WithVersion.
func (b *Bucket) ExtendRetention(ctx context.Context, object string, until time.Time, options ...ExtendRetentionOption) (*ObjectAttrs, error) {
	var opt extendRetentionOptions
	for _, o := range options {
		o.applyExtendRetention(&opt)
	}
	if until.IsZero() {
		return nil, fmt.Errorf("%w: ExtendRetention requires a non-zero time", ErrInvalidArgument)
	}
	res, err := b.impl.ExtendRetention(types.ExtendRetentionData{
		Ctx:     ctx,
		Object:  b.toCloudObject(object),
		Until:   until,
		Version: opt.version,
	})
	if err != nil {
		return nil, err
	}
	return b.mapAttrs(res), nil
}

var (
	// ErrObjectNotFound is returned when the requested object does not exist in the bucket.
	ErrObjectNotFound = types.ErrObjectNotExist

	// ErrPreconditionFailed is returned when a precondition for an operation is not met,
	// such as when an object already exists and Preconditions.NotExists is true.
	ErrPreconditionFailed = types.ErrPreconditionFailed

	// ErrInvalidArgument is returned when an operation receives an invalid or
	// out-of-bounds argument, such as an excessively long TTL for a signed URL.
	// The error message explains what was invalid.
	ErrInvalidArgument = types.ErrInvalidArgument

	// ErrObjectRetained is returned when a retention policy prevents an object from
	// being removed or overwritten. AWS never returns this error; on AWS, the
	// operation succeeds while the retained version remains underneath.
	ErrObjectRetained = types.ErrObjectRetained
)

// Attrs returns the attributes of an object in the bucket.
// If the object does not exist, it returns ErrObjectNotFound.
func (b *Bucket) Attrs(ctx context.Context, object string, options ...AttrsOption) (*ObjectAttrs, error) {
	var opt attrsOptions
	for _, o := range options {
		o.applyAttrs(&opt)
	}

	var (
		attrs    *types.ObjectAttrs
		attrsErr error
	)

	attrs, attrsErr = b.impl.Attrs(types.AttrsData{
		Ctx:     ctx,
		Object:  b.toCloudObject(object),
		Version: opt.version,
	})
	if attrsErr != nil {
		return nil, attrsErr
	}

	return b.mapAttrs(attrs), nil
}

// SignedUploadURL generates a pre-signed URL for uploading an object to the bucket.
//
// Anyone with the URL can write to the specified object without additional
// authentication until the URL expires.
func (b *Bucket) SignedUploadURL(ctx context.Context, object string, options ...UploadURLOption) (*SignedUploadURL, error) {
	var opt uploadURLOptions
	for _, o := range options {
		o.applyUploadURL(&opt)
	}
	if opt.TTL == 0 {
		opt.TTL = time.Hour
	}
	if opt.TTL > 7*24*time.Hour {
		return nil, types.ErrInvalidArgument
	}
	url, err := b.impl.SignedUploadURL(types.UploadURLData{
		Ctx:    ctx,
		Object: b.toCloudObject(object),
		TTL:    opt.TTL,
	})
	if err != nil {
		return nil, err
	}
	return &SignedUploadURL{URL: url}, nil
}

// SignedDownloadURL generates a pre-signed URL for downloading an object from the bucket.
//
// Anyone with the URL can read the specified object without additional
// authentication until the URL expires.
func (b *Bucket) SignedDownloadURL(ctx context.Context, object string, options ...DownloadURLOption) (*SignedDownloadURL, error) {
	var opt downloadURLOptions
	for _, o := range options {
		o.applyDownloadURL(&opt)
	}
	if opt.TTL == 0 {
		opt.TTL = time.Hour
	}
	if opt.TTL > 7*24*time.Hour {
		return nil, types.ErrInvalidArgument
	}
	url, err := b.impl.SignedDownloadURL(types.DownloadURLData{
		Ctx:    ctx,
		Object: b.toCloudObject(object),
		TTL:    opt.TTL,
	})
	if err != nil {
		return nil, err
	}
	return &SignedDownloadURL{URL: url}, nil
}

// Exists reports whether an object exists in the bucket.
func (b *Bucket) Exists(ctx context.Context, object string, options ...ExistsOption) (bool, error) {
	var opt existsOptions
	for _, o := range options {
		o.applyExists(&opt)
	}

	var (
		// attrs    *types.ObjectAttrs
		attrsErr error
	)

	// attrs, attrsErr = b.impl.Attrs(types.AttrsData{
	_, attrsErr = b.impl.Attrs(types.AttrsData{
		Ctx:     ctx,
		Object:  b.toCloudObject(object),
		Version: opt.version,
	})
	if errors.Is(attrsErr, ErrObjectNotFound) {
		return false, nil
	} else if attrsErr != nil {
		return false, attrsErr
	}
	return true, nil
}

func (b *Bucket) toCloudObject(object string) types.CloudObject {
	return types.CloudObject(object)
}

func (b *Bucket) fromCloudObject(object types.CloudObject) string {
	return string(object)
}

func ptrOrNil[V comparable](val V) *V {
	var zero V
	if val != zero {
		return &val
	}
	return nil
}
