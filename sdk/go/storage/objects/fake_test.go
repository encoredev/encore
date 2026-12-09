package objects

import (
	"bytes"
	"io"
	"iter"
	"strings"

	"sdk.encore.dev/v2/storage/objects/internal/types"
)

// fakeBucket is a types.BucketImpl that records what each call was given and
// answers with attrs, entries and versions, and a download with data (or
// with downloadErr).
type fakeBucket struct {
	attrs       *types.ObjectAttrs
	data        string
	info        types.DownloadInfo
	downloadErr error
	downloads   []types.DownloadData
	// If set, a download answers only once this is closed.
	hold     chan struct{}
	entries  []*types.ListEntry
	versions []*types.ObjectVersion
	listErr  error // yielded before the entries

	uploads  []types.UploadData
	uploaded bytes.Buffer
	removes  []types.RemoveData
	updates  []types.UpdateAttrsData
	extends  []types.ExtendRetentionData
	lists    []types.ListData
}

var _ types.BucketImpl = (*fakeBucket)(nil)

// newFakeBucket is a bucket over a fakeBucket that answers with attrs.
func newFakeBucket(name string) (*Bucket, *fakeBucket) {
	f := &fakeBucket{attrs: &types.ObjectAttrs{Object: "answer", ETag: "etag-1", Version: "1"}}
	return &Bucket{impl: f, name: name}, f
}

func (f *fakeBucket) Upload(data types.UploadData) (types.Uploader, error) {
	f.uploads = append(f.uploads, data)
	return fakeUploader{f}, nil
}

func (f *fakeBucket) Download(data types.DownloadData) (types.Downloader, *types.DownloadInfo, error) {
	if f.hold != nil {
		<-f.hold
	}
	f.downloads = append(f.downloads, data)
	if f.downloadErr != nil {
		return nil, nil, f.downloadErr
	}
	info := f.info
	return &fakeDownloader{r: strings.NewReader(f.data)}, &info, nil
}

func (f *fakeBucket) List(data types.ListData) iter.Seq2[*types.ListEntry, error] {
	f.lists = append(f.lists, data)
	return func(yield func(*types.ListEntry, error) bool) {
		if f.listErr != nil && !yield(nil, f.listErr) {
			return
		}
		for _, e := range f.entries {
			if !yield(e, nil) {
				return
			}
		}
	}
}

func (f *fakeBucket) ListVersions(data types.ListData) iter.Seq2[*types.ObjectVersion, error] {
	f.lists = append(f.lists, data)
	return func(yield func(*types.ObjectVersion, error) bool) {
		for _, v := range f.versions {
			if !yield(v, nil) {
				return
			}
		}
	}
}

func (f *fakeBucket) Remove(data types.RemoveData) error {
	f.removes = append(f.removes, data)
	return nil
}

func (f *fakeBucket) Attrs(data types.AttrsData) (*types.ObjectAttrs, error) {
	return f.attrs, nil
}

func (f *fakeBucket) SignedUploadURL(data types.UploadURLData) (string, error) {
	panic("not used")
}

func (f *fakeBucket) SignedDownloadURL(data types.DownloadURLData) (string, error) {
	panic("not used")
}

func (f *fakeBucket) PublicURL(object types.CloudObject) (string, error) {
	panic("not used")
}

func (f *fakeBucket) UpdateAttrs(data types.UpdateAttrsData) (*types.ObjectAttrs, error) {
	f.updates = append(f.updates, data)
	return f.attrs, nil
}

func (f *fakeBucket) ExtendRetention(data types.ExtendRetentionData) (*types.ObjectAttrs, error) {
	f.extends = append(f.extends, data)
	return f.attrs, nil
}

type fakeUploader struct{ f *fakeBucket }

func (u fakeUploader) Write(p []byte) (int, error)           { return u.f.uploaded.Write(p) }
func (u fakeUploader) Abort(err error)                       {}
func (u fakeUploader) Complete() (*types.ObjectAttrs, error) { return u.f.attrs, nil }

// fakeDownloader reads r, then fails with err (io.EOF if nil), and counts how
// often it is closed.
type fakeDownloader struct {
	r      *strings.Reader
	err    error
	closes int
}

func (d *fakeDownloader) Read(p []byte) (int, error) {
	n, err := d.r.Read(p)
	if err == io.EOF && d.err != nil {
		err = d.err
	}
	return n, err
}

func (d *fakeDownloader) Close() error { d.closes++; return nil }
