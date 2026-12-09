package objects

import (
	"context"
	"errors"
	"fmt"
	"iter"
	"sync"
	"time"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/internal/testscope"
	"sdk.encore.dev/v2/storage/objects/internal/types"
)

// coreBucket implements types.BucketImpl over the Rust SDK core. The underlying
// bucket handle is opened lazily and cached. The core addresses objects by their
// logical names and applies the bucket key prefix itself.
type coreBucket struct {
	name string

	once sync.Once
	b    *sdkcore.Bucket
	err  error
}

func newCoreBucket(name string) *coreBucket {
	return &coreBucket{name: name}
}

var _ types.BucketImpl = (*coreBucket)(nil)

// bucket is the bucket's handle for a call made with ctx: in a test, the
// test's own instance's (see encoretest).
func (c *coreBucket) bucket(ctx context.Context) (*sdkcore.Bucket, error) {
	s, err := testscope.Lookup(ctx)
	if err != nil {
		return nil, err
	}
	if s != nil {
		return s.Bucket(c.name)
	}
	c.once.Do(func() { c.b, c.err = sdkcore.OpenBucket(c.name) })
	return c.b, c.err
}

func (c *coreBucket) Upload(data types.UploadData) (types.Uploader, error) {
	b, err := c.bucket(data.Ctx)
	if err != nil {
		return nil, err
	}
	up, err := b.UploadOpen(sdkcore.SpanParent(data.Ctx), string(data.Object), sdkcore.UploadOptions{
		UploadAttrs:  coreAttrs(data.Attrs),
		StorageClass: data.Attrs.StorageClass,
		RetainUntil:  data.Attrs.RetainUntil,
		NotExists:    data.Pre.NotExists,
		IfMatch:      coreRevision(data.Pre.IfMatch),
	})
	if err != nil {
		return nil, mapObjErr(err)
	}
	return &coreUploader{ctx: data.Ctx, up: up}, nil
}

func (c *coreBucket) Download(data types.DownloadData) (types.Downloader, *types.DownloadInfo, error) {
	b, err := c.bucket(data.Ctx)
	if err != nil {
		return nil, nil, err
	}
	// The core takes the range as scalars, where a negative offset means
	// "no range", a negative length "to the end of the object", and a last
	// that is not negative the object's last so many bytes instead.
	rangeOffset, rangeLength, rangeLast := int64(-1), int64(-1), int64(-1)
	if r := data.Range; r != nil && r.FromEnd {
		rangeLast = r.Length
	} else if r != nil {
		rangeOffset, rangeLength = r.Offset, r.Length
	}
	dl, info, err := b.DownloadOpen(sdkcore.SpanParent(data.Ctx), string(data.Object), data.Version, rangeOffset, rangeLength, rangeLast)
	if err != nil {
		return nil, nil, mapObjErr(err)
	}
	return &coreDownloader{dl: dl}, &types.DownloadInfo{
		Revision:     types.Revision{ETag: info.ETag, Version: info.Version},
		Size:         int64(info.Size),
		ContentType:  info.ContentType,
		LastModified: info.LastModified,
	}, nil
}

func (c *coreBucket) List(data types.ListData) iter.Seq2[*types.ListEntry, error] {
	return func(yield func(*types.ListEntry, error) bool) {
		b, err := c.bucket(data.Ctx)
		if err != nil {
			yield(nil, err)
			return
		}
		var limit uint64
		if data.Limit != nil && *data.Limit > 0 {
			limit = uint64(*data.Limit)
		}
		lister, err := b.ListOpen(sdkcore.SpanParent(data.Ctx), data.Prefix, data.Delimiter, limit)
		if err != nil {
			yield(nil, mapObjErr(err))
			return
		}
		defer lister.Free()
		for {
			entry, ok, err := lister.Next()
			if err != nil {
				yield(nil, mapObjErr(err))
				return
			}
			if !ok {
				return
			}
			if !yield(&types.ListEntry{
				Object:       types.CloudObject(entry.Name),
				Size:         int64(entry.Size),
				ETag:         entry.ETag,
				LastModified: entry.LastModified,
				IsPrefix:     entry.IsPrefix,
			}, nil) {
				return
			}
		}
	}
}

func (c *coreBucket) ListVersions(data types.ListData) iter.Seq2[*types.ObjectVersion, error] {
	return func(yield func(*types.ObjectVersion, error) bool) {
		b, err := c.bucket(data.Ctx)
		if err != nil {
			yield(nil, err)
			return
		}
		var limit uint64
		if data.Limit != nil && *data.Limit > 0 {
			limit = uint64(*data.Limit)
		}
		lister, err := b.ListVersionsOpen(sdkcore.SpanParent(data.Ctx), data.Prefix, limit)
		if err != nil {
			yield(nil, mapObjErr(err))
			return
		}
		defer lister.Free()
		for {
			v, ok, err := lister.Next()
			if err != nil {
				yield(nil, mapObjErr(err))
				return
			}
			if !ok {
				return
			}
			if !yield(&types.ObjectVersion{
				Object:       types.CloudObject(v.Name),
				Version:      v.Version,
				Size:         int64(v.Size),
				ETag:         v.ETag,
				Latest:       v.Latest,
				LastModified: v.LastModified,
			}, nil) {
				return
			}
		}
	}
}

func (c *coreBucket) UpdateAttrs(data types.UpdateAttrsData) (*types.ObjectAttrs, error) {
	b, err := c.bucket(data.Ctx)
	if err != nil {
		return nil, err
	}
	a, err := b.UpdateAttrs(sdkcore.SpanParent(data.Ctx), string(data.Object), sdkcore.UpdateAttrs{
		ContentType:        data.ContentType,
		CacheControl:       data.CacheControl,
		ContentDisposition: data.ContentDisposition,
		Metadata:           data.Metadata,
		Version:            data.Version,
		IfMatch:            coreRevision(data.IfMatch),
	})
	if err != nil {
		return nil, mapObjErr(err)
	}
	return toObjectAttrs(a), nil
}

func (c *coreBucket) ExtendRetention(data types.ExtendRetentionData) (*types.ObjectAttrs, error) {
	b, err := c.bucket(data.Ctx)
	if err != nil {
		return nil, err
	}
	a, err := b.ExtendRetention(sdkcore.SpanParent(data.Ctx), string(data.Object), data.Version, data.Until)
	if err != nil {
		return nil, mapObjErr(err)
	}
	return toObjectAttrs(a), nil
}

func (c *coreBucket) Remove(data types.RemoveData) error {
	b, err := c.bucket(data.Ctx)
	if err != nil {
		return err
	}
	return mapObjErr(b.Delete(sdkcore.SpanParent(data.Ctx), string(data.Object), data.Version, coreRevision(data.IfMatch)))
}

func (c *coreBucket) Attrs(data types.AttrsData) (*types.ObjectAttrs, error) {
	b, err := c.bucket(data.Ctx)
	if err != nil {
		return nil, err
	}
	a, err := b.Attrs(sdkcore.SpanParent(data.Ctx), string(data.Object), data.Version)
	if err != nil {
		return nil, mapObjErr(err)
	}
	return toObjectAttrs(a), nil
}

func (c *coreBucket) SignedUploadURL(data types.UploadURLData) (string, error) {
	b, err := c.bucket(data.Ctx)
	if err != nil {
		return "", err
	}
	url, err := b.SignedUploadURL(sdkcore.SpanParent(data.Ctx), string(data.Object), ttlSeconds(data.TTL))
	return url, mapObjErr(err)
}

func (c *coreBucket) SignedDownloadURL(data types.DownloadURLData) (string, error) {
	b, err := c.bucket(data.Ctx)
	if err != nil {
		return "", err
	}
	url, err := b.SignedDownloadURL(sdkcore.SpanParent(data.Ctx), string(data.Object), ttlSeconds(data.TTL))
	return url, mapObjErr(err)
}

var (
	errUploadClosed   = errors.New("objects: write to a closed upload")
	errDownloadClosed = errors.New("objects: read from a closed download")
)

// coreUploader adapts sdkcore.Uploader to types.Uploader. The upload ends at
// the first Complete or Abort, which frees the core's handle; after that,
// Complete returns how it ended and Write fails. Once the upload's context
// is canceled, it writes nothing more, and Complete aborts it.
type coreUploader struct {
	ctx   context.Context
	up    *sdkcore.Uploader
	ended bool
	attrs *types.ObjectAttrs // the object's, once the upload completed
	err   error              // why the upload failed or was aborted
}

func (u *coreUploader) Write(p []byte) (int, error) {
	if u.ended {
		if u.err != nil {
			return 0, u.err
		}
		return 0, errUploadClosed
	}
	if err := u.canceled(); err != nil {
		return 0, err
	}
	n, err := u.up.Write(p)
	return n, mapObjErr(err)
}

func (u *coreUploader) Abort(err error) {
	if u.ended {
		return
	}
	u.up.Abort()
	u.up.Free()
	u.ended, u.err = true, err
}

func (u *coreUploader) Complete() (*types.ObjectAttrs, error) {
	if u.ended {
		return u.attrs, u.err
	}
	if err := u.canceled(); err != nil {
		u.Abort(err)
		return nil, err
	}
	a, err := u.up.Complete()
	u.up.Free()
	u.ended = true
	if err != nil {
		u.err = mapObjErr(err)
		return nil, u.err
	}
	u.attrs = toObjectAttrs(a)
	return u.attrs, nil
}

// canceled is the error of the upload's context, if it is done.
func (u *coreUploader) canceled() error {
	if u.ctx == nil {
		return nil
	}
	return u.ctx.Err()
}

// coreDownloader adapts sdkcore.Downloader to types.Downloader.
type coreDownloader struct {
	dl     *sdkcore.Downloader
	closed bool
}

// Read maps the core's sentinels like every other operation.
func (d *coreDownloader) Read(p []byte) (int, error) {
	if d.closed {
		return 0, errDownloadClosed
	}
	n, err := d.dl.Read(p)
	return n, mapObjErr(err)
}

func (d *coreDownloader) Close() error {
	if !d.closed {
		d.dl.Free()
		d.closed = true
	}
	return nil
}

func toObjectAttrs(a sdkcore.ObjectAttrs) *types.ObjectAttrs {
	return &types.ObjectAttrs{
		Object:             types.CloudObject(a.Name),
		Version:            a.Version,
		ContentType:        a.ContentType,
		Size:               int64(a.Size),
		ETag:               a.ETag,
		CacheControl:       a.CacheControl,
		ContentDisposition: a.ContentDisposition,
		Metadata:           a.Metadata,
		LastModified:       a.LastModified,
		StorageClass:       a.StorageClass,
		RetainUntil:        a.RetainUntil,
	}
}

func coreAttrs(a types.UploadAttrs) sdkcore.UploadAttrs {
	return sdkcore.UploadAttrs{
		ContentType:        a.ContentType,
		CacheControl:       a.CacheControl,
		ContentDisposition: a.ContentDisposition,
		Metadata:           a.Metadata,
	}
}

func coreRevision(r *types.Revision) *sdkcore.Revision {
	if r == nil {
		return nil
	}
	return &sdkcore.Revision{ETag: r.ETag, Version: r.Version}
}

func ttlSeconds(d time.Duration) uint64 {
	if d <= 0 {
		return 0
	}
	return uint64(d / time.Second)
}

// mapObjErr translates sdkcore object sentinels to the objects package's public
// sentinels so callers can test with errors.Is. An invalid argument keeps the
// core's reason.
func mapObjErr(err error) error {
	var invalid *sdkcore.InvalidArgumentError
	switch {
	case err == nil:
		return nil
	case errors.Is(err, sdkcore.ErrObjectNotFound):
		return types.ErrObjectNotExist
	case errors.Is(err, sdkcore.ErrPreconditionFailed):
		return types.ErrPreconditionFailed
	case errors.Is(err, sdkcore.ErrObjectRetained):
		return types.ErrObjectRetained
	case errors.As(err, &invalid):
		if invalid.Msg == "" {
			return types.ErrInvalidArgument
		}
		return fmt.Errorf("%w: %s", types.ErrInvalidArgument, invalid.Msg)
	default:
		return err
	}
}

func (c *coreBucket) PublicURL(object types.CloudObject) (string, error) {
	b, err := c.bucket(context.Background())
	if err != nil {
		return "", err
	}
	u, err := b.PublicURL(string(object))
	return u, mapObjErr(err)
}
