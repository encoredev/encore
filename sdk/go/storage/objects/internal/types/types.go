package types

import (
	"context"
	"errors"
	"io"
	"iter"
	"time"
)

type BucketImpl interface {
	Upload(data UploadData) (Uploader, error)
	// Download begins a download, and returns once the provider has
	// answered: with what it says of the object, and its bytes to read.
	Download(data DownloadData) (Downloader, *DownloadInfo, error)
	List(data ListData) iter.Seq2[*ListEntry, error]
	Remove(data RemoveData) error
	Attrs(data AttrsData) (*ObjectAttrs, error)
	SignedUploadURL(data UploadURLData) (string, error)
	SignedDownloadURL(data DownloadURLData) (string, error)
	PublicURL(object CloudObject) (string, error)
	ListVersions(data ListData) iter.Seq2[*ObjectVersion, error]
	UpdateAttrs(data UpdateAttrsData) (*ObjectAttrs, error)
	ExtendRetention(data ExtendRetentionData) (*ObjectAttrs, error)
}

// CloudObject is the cloud name for an object.
// It can differ from the logical name when using a prefix bucket.
type CloudObject string

func (o CloudObject) String() string { return string(o) }

type UploadData struct {
	Ctx    context.Context
	Object CloudObject

	Attrs UploadAttrs
	Pre   Preconditions
}

type Preconditions struct {
	NotExists bool
	IfMatch   *Revision
}

// Revision identifies the revision of an object an IfMatch precondition names.
type Revision struct {
	ETag    string
	Version string
}

type UploadAttrs struct {
	ContentType        string
	CacheControl       string
	ContentDisposition string
	Metadata           map[string]string
	StorageClass       string
	RetainUntil        time.Time // zero: none
}

type Uploader interface {
	io.Writer
	Abort(err error)
	Complete() (*ObjectAttrs, error)
}

type DownloadData struct {
	Ctx    context.Context
	Object CloudObject

	// Non-zero to download a specific version
	Version string

	// Non-nil to download only a byte range of the object.
	Range *ByteRange
}

// ByteRange is a contiguous byte range within an object.
type ByteRange struct {
	// Offset is the zero-based index of the first byte to read.
	Offset int64

	// Length is the number of bytes to read,
	// or negative to read to the end of the object.
	Length int64

	// FromEnd says the range is the object's last Length bytes, in which
	// case Offset is not looked at.
	FromEnd bool
}

// DownloadInfo is what a download's response says of the object being read.
type DownloadInfo struct {
	// Revision is the revision the bytes are of.
	Revision Revision
	// Size is the whole object's, also when a range is read.
	Size         int64
	ContentType  string
	LastModified time.Time
}

type Downloader interface {
	io.Reader
	io.Closer
}

type ObjectAttrs struct {
	Object             CloudObject
	Version            string
	ContentType        string
	Size               int64
	ETag               string
	CacheControl       string
	ContentDisposition string
	Metadata           map[string]string
	LastModified       time.Time
	StorageClass       string
	RetainUntil        time.Time
}

type ListData struct {
	Ctx       context.Context
	Prefix    string
	Delimiter string
	Limit     *int64
}

type ListEntry struct {
	Object       CloudObject
	Size         int64
	ETag         string
	LastModified time.Time // zero for a prefix, or if unknown
	IsPrefix     bool
}

type ObjectVersion struct {
	Object       CloudObject
	Version      string
	Size         int64
	ETag         string
	Latest       bool
	LastModified time.Time
}

type RemoveData struct {
	Ctx    context.Context
	Object CloudObject

	Version string    // non-zero means specific version
	IfMatch *Revision // non-nil to remove only that revision
}

type UpdateAttrsData struct {
	Ctx    context.Context
	Object CloudObject

	ContentType        *string
	CacheControl       *string
	ContentDisposition *string
	Metadata           map[string]string // nil: unchanged

	Version string
	IfMatch *Revision
}

type ExtendRetentionData struct {
	Ctx    context.Context
	Object CloudObject

	Until   time.Time
	Version string
}

type AttrsData struct {
	Ctx    context.Context
	Object CloudObject

	Version string // non-zero means specific version
}

type UploadURLData struct {
	Ctx    context.Context
	Object CloudObject

	TTL time.Duration
}

type DownloadURLData struct {
	Ctx    context.Context
	Object CloudObject

	TTL time.Duration
}

//publicapigen:keep
var (
	//publicapigen:keep
	ErrObjectNotExist = errors.New("objects: object doesn't exist")
	//publicapigen:keep
	ErrPreconditionFailed = errors.New("objects: precondition failed")
	//publicapigen:keep
	ErrInvalidArgument = errors.New("objects: invalid argument")
	//publicapigen:keep
	ErrObjectRetained = errors.New("objects: object is retained")
)
