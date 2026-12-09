package objects

import (
	"context"
	"iter"
	"net/url"
	"time"
)

// BucketPerms is the type constraint for all permission-declaring
// interfaces that can be used with BucketRef.
type BucketPerms interface {
	perms()
}

// ReadWriter is a convenience permission interface that combines
// all read-write permissions.
type ReadWriter interface {
	Uploader
	SignedUploader
	Downloader
	SignedDownloader
	Remover
	Lister
	Attrser
	AttrsUpdater
	IfMatchUploader
	IfMatchRemover
}

// Uploader is the interface for uploading objects to a bucket.
// Use it with [BucketRef] to create a reference that can upload objects.
//
// For example:
//
//	var MyBucket = objects.NewBucket(...)
//	var ref = objects.BucketRef[objects.Uploader](MyBucket)
//
// The returned reference can be passed freely within the service without
// Encore's static analysis restrictions that apply to MyBucket.
type Uploader interface {
	// Upload begins uploading an object to the bucket.
	Upload(ctx context.Context, object string, options ...UploadOption) *Writer

	perms()
}

// SignedUploader is the interface for creating pre-signed upload URLs for a bucket.
// Use it with [BucketRef] to create a reference that can generate upload URLs.
//
// For example:
//
//	var MyBucket = objects.NewBucket(...)
//	var ref = objects.BucketRef[objects.SignedUploader](MyBucket)
//
// The returned reference can be passed freely within the service without
// Encore's static analysis restrictions that apply to MyBucket.
type SignedUploader interface {
	// SignedUploadURL returns a signed URL for uploading directly to storage
	// without additional authentication.
	SignedUploadURL(ctx context.Context, object string, options ...UploadURLOption) (*SignedUploadURL, error)

	perms()
}

// Downloader is the interface for downloading objects from a bucket.
// Use it with [BucketRef] to create a reference that can download objects.
//
// For example:
//
//	var MyBucket = objects.NewBucket(...)
//	var ref = objects.BucketRef[objects.Downloader](MyBucket)
//
// The returned reference can be passed freely within the service without
// Encore's static analysis restrictions that apply to MyBucket.
type Downloader interface {
	// Download downloads an object from the bucket.
	Download(ctx context.Context, object string, options ...DownloadOption) *Reader

	perms()
}

// SignedDownloader is the interface for creating pre-signed download URLs for a bucket.
// Use it with [BucketRef] to create a reference that can generate download URLs.
//
// For example:
//
//	var MyBucket = objects.NewBucket(...)
//	var ref = objects.BucketRef[objects.SignedDownloader](MyBucket)
//
// The returned reference can be passed freely within the service without
// Encore's static analysis restrictions that apply to MyBucket.
type SignedDownloader interface {
	// SignedDownloadURL returns a signed URL for downloading directly from storage
	// without additional authentication.
	SignedDownloadURL(ctx context.Context, object string, options ...DownloadURLOption) (*SignedDownloadURL, error)

	perms()
}

// Lister is the interface for listing objects and versions in a bucket.
// Use it with [BucketRef] to create a reference that can list bucket contents.
//
// For example:
//
//	var MyBucket = objects.NewBucket(...)
//	var ref = objects.BucketRef[objects.Lister](MyBucket)
//
// The returned reference can be passed freely within the service without
// Encore's static analysis restrictions that apply to MyBucket.
type Lister interface {
	// List lists objects in the bucket.
	List(ctx context.Context, query *Query, options ...ListOption) iter.Seq2[*ListEntry, error]

	// ListVersions lists the stored versions of objects in the bucket.
	ListVersions(ctx context.Context, query *Query, options ...ListOption) iter.Seq2[*ObjectVersion, error]

	perms()
}

// Remover is the interface for removing objects from a bucket.
// Use it with [BucketRef] to create a reference that can remove objects.
//
// For example:
//
//	var MyBucket = objects.NewBucket(...)
//	var ref = objects.BucketRef[objects.Remover](MyBucket)
//
// The returned reference can be passed freely within the service without
// Encore's static analysis restrictions that apply to MyBucket.
type Remover interface {
	// Remove removes an object from the bucket.
	Remove(ctx context.Context, object string, options ...RemoveOption) error

	perms()
}

// Attrser is the interface for inspecting object attributes and existence in a bucket.
// Use it with [BucketRef] to create a reference that can inspect object attributes.
//
// For example:
//
//	var MyBucket = objects.NewBucket(...)
//	var ref = objects.BucketRef[objects.Attrser](MyBucket)
//
// The returned reference can be passed freely within the service without
// Encore's static analysis restrictions that apply to MyBucket.
type Attrser interface {
	// Attrs returns the attributes of an object.
	Attrs(ctx context.Context, object string, options ...AttrsOption) (*ObjectAttrs, error)

	// Exists reports whether an object exists in the bucket.
	Exists(ctx context.Context, object string, options ...ExistsOption) (bool, error)

	perms()
}

// PublicURLer is the interface for resolving public URLs for objects in a bucket.
// Use it with [BucketRef] to create a reference that can resolve public URLs.
//
// For example:
//
//	var MyBucket = objects.NewBucket(...)
//	var ref = objects.BucketRef[objects.PublicURLer](MyBucket)
//
// The returned reference can be passed freely within the service without
// Encore's static analysis restrictions that apply to MyBucket.
type PublicURLer interface {
	// PublicURL returns the public URL for retrieving an object.
	PublicURL(object string, options ...PublicURLOption) *url.URL

	perms()
}

// AttrsUpdater is the interface for updating object attributes and extending retention.
// Use it with [BucketRef] to create a reference that can update object attributes.
//
// For example:
//
//	var MyBucket = objects.NewBucket(...)
//	var ref = objects.BucketRef[objects.AttrsUpdater](MyBucket)
//
// The returned reference can be passed freely within the service without
// Encore's static analysis restrictions that apply to MyBucket.
type AttrsUpdater interface {
	// UpdateAttrs updates selected attributes of an object.
	UpdateAttrs(ctx context.Context, object string, attrs UpdateAttrs, options ...UpdateAttrsOption) (*ObjectAttrs, error)

	// ExtendRetention extends an object's retention period to at least until.
	ExtendRetention(ctx context.Context, object string, until time.Time, options ...ExtendRetentionOption) (*ObjectAttrs, error)

	perms()
}

// IfMatchUploader is the interface for conditionally uploading objects with UploadIfMatch.
// Use it with [BucketRef] to create a reference that can perform conditional uploads.
//
// On AWS, this also grants read access to objects in the bucket, which conditional
// writes require.
//
// For example:
//
//	var MyBucket = objects.NewBucket(...)
//	var ref = objects.BucketRef[objects.IfMatchUploader](MyBucket)
//
// The returned reference can be passed freely within the service without
// Encore's static analysis restrictions that apply to MyBucket.
type IfMatchUploader interface {
	// UploadIfMatch uploads an object only if its current revision still matches rev.
	UploadIfMatch(ctx context.Context, object string, rev Revision, options ...UploadOption) *Writer

	perms()
}

// IfMatchRemover is the interface for conditionally removing objects with RemoveIfMatch.
// Use it with [BucketRef] to create a reference that can perform conditional deletes.
//
// On AWS, this also grants read access to objects in the bucket, which conditional
// deletes require. Cloudflare R2 does not support conditional deletes.
//
// For example:
//
//	var MyBucket = objects.NewBucket(...)
//	var ref = objects.BucketRef[objects.IfMatchRemover](MyBucket)
//
// The returned reference can be passed freely within the service without
// Encore's static analysis restrictions that apply to MyBucket.
type IfMatchRemover interface {
	// RemoveIfMatch removes an object only if its current revision still matches rev.
	RemoveIfMatch(ctx context.Context, object string, rev Revision) error

	perms()
}

// BucketRef returns a scoped interface reference to a bucket that can be passed
// freely within a service without Encore's static analysis restrictions on *Bucket.
//
// The type argument P declares the permitted operations (implementing BucketPerms),
// and the returned reference is scoped to those permissions.
//
// For example:
//
//	var MyBucket = objects.NewBucket(...)
//	var ref = objects.BucketRef[objects.ReadWriter](MyBucket)
//	// ref.Upload(...) can now be used to upload objects to MyBucket.
//
// Combine multiple permissions by embedding permission interfaces in a custom interface:
//
//	var ref = objects.BucketRef[interface { objects.Uploader; objects.Downloader }](MyBucket)
func BucketRef[P BucketPerms](bucket *Bucket) P {
	return any(bucketRef{Bucket: bucket}).(P)
}

type bucketRef struct {
	*Bucket
}

func (r bucketRef) perms() {}
