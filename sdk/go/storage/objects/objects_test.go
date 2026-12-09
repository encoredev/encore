package objects

import (
	"context"
	"errors"
	"io"
	"maps"
	"os"
	"reflect"
	"strings"
	"testing"
	"time"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/internal/testruntime"
	"sdk.encore.dev/v2/storage/objects/internal/types"
)

// obj is a message of the runtime config, written as JSON.
type obj = testruntime.Object

// emulator is the GCS emulator the end-to-end tests run against, from
// ENCORE_TEST_GCS_ENDPOINT. They skip without one.
var emulator = os.Getenv("ENCORE_TEST_GCS_ENDPOINT")

// TestMain runs the tests with a public bucket, "avatars", a private one,
// "invoices", and for the end-to-end tests "versioned", "evidence"
// (with object retention) and "ledger" (with a day's retention), on an
// anonymous local GCS endpoint. Unless ENCORE_TEST_GCS_ENDPOINT names an
// emulator, set up so, nothing can be sent to it: port 0, which every OS
// refuses at once. A closed port such as 1 is refused at once on Linux and
// macOS, but Windows retries the connection for about a second first, which
// the hundreds of uploads some tests make add up to minutes of.
func TestMain(m *testing.M) {
	endpoint := "http://127.0.0.1:0"
	if emulator != "" {
		endpoint = emulator
	}
	testruntime.Set(obj{
		"environment": obj{
			"app_id": "test-app", "app_slug": "test-app", "env_id": "test-env", "env_name": "test",
			"env_type": "development", "cloud": "local",
		},
		"infra": obj{"resources": obj{
			"bucket_clusters": []obj{{
				"rid": "objects",
				"buckets": []obj{
					{"rid": "avatars", "encore_name": "avatars", "cloud_name": "avatars", "public_base_url": "https://cdn.example.com/avatars"},
					{"rid": "invoices", "encore_name": "invoices", "cloud_name": "invoices"},
					{"rid": "versioned", "encore_name": "versioned", "cloud_name": "versioned", "versioned": true},
					{"rid": "evidence", "encore_name": "evidence", "cloud_name": "evidence"},
					{"rid": "ledger", "encore_name": "ledger", "cloud_name": "ledger"},
				},
				"provider": obj{"gcs": obj{"endpoint": endpoint, "anonymous": true}},
			}},
		}},
		"deployment": obj{"deploy_id": "test-deploy", "hosted_services": []obj{{"name": "svc"}}},
	})
	os.Exit(m.Run())
}

func TestAPublicBucketsURLsComeFromTheCore(t *testing.T) {
	u := NewBucket("avatars", BucketConfig{Public: true}).PublicURL("users/a b.png")
	if got, want := u.String(), "https://cdn.example.com/avatars/users/a%20b.png"; got != want {
		t.Errorf("PublicURL = %s, want %s", got, want)
	}
}

func TestAPrivateBucketHasNoPublicURL(t *testing.T) {
	defer func() {
		if recover() == nil {
			t.Error("PublicURL on a private bucket did not panic")
		}
	}()
	NewBucket("invoices", BucketConfig{}).PublicURL("x")
}

func TestReferencesAreScopedToTheirPermissions(t *testing.T) {
	avatars := NewBucket("avatars", BucketConfig{Public: true})
	ref := BucketRef[interface {
		Uploader
		PublicURLer
	}](avatars)
	if got := ref.PublicURL("me.png").String(); got != "https://cdn.example.com/avatars/me.png" {
		t.Errorf("PublicURL through a reference = %s", got)
	}
}

// Every reference to a bucket with the new permission.
var (
	_ AttrsUpdater    = BucketRef[AttrsUpdater](nil)
	_ AttrsUpdater    = BucketRef[ReadWriter](nil)
	_ IfMatchUploader = BucketRef[IfMatchUploader](nil)
	_ IfMatchUploader = BucketRef[ReadWriter](nil)
	_ IfMatchRemover  = BucketRef[IfMatchRemover](nil)
	_ IfMatchRemover  = BucketRef[ReadWriter](nil)
)

func TestAnUploadSendsItsAttributesAndPreconditions(t *testing.T) {
	b, f := newFakeBucket("b")
	until := time.Date(2033, 1, 1, 0, 0, 0, 0, time.UTC)
	w := b.Upload(context.Background(), "a.pdf",
		WithUploadAttrs(UploadAttrs{
			ContentType:        "application/pdf",
			CacheControl:       "public, max-age=3600",
			ContentDisposition: `attachment; filename="invoice.pdf"`,
			Metadata:           map[string]string{"owner": "42"},
			StorageClass:       StorageCold,
			RetainUntil:        until,
		}),
		WithPreconditions(Preconditions{NotExists: true}))
	if _, err := io.WriteString(w, "data"); err != nil {
		t.Fatal(err)
	}
	if err := w.Close(); err != nil {
		t.Fatal(err)
	}

	want := types.UploadData{
		Ctx:    context.Background(),
		Object: "a.pdf",
		Attrs: types.UploadAttrs{
			ContentType:        "application/pdf",
			CacheControl:       "public, max-age=3600",
			ContentDisposition: `attachment; filename="invoice.pdf"`,
			Metadata:           map[string]string{"owner": "42"},
			StorageClass:       "cold",
			RetainUntil:        until,
		},
		Pre: types.Preconditions{NotExists: true},
	}
	if len(f.uploads) != 1 || !reflect.DeepEqual(f.uploads[0], want) {
		t.Errorf("uploads = %+v, want %+v", f.uploads, want)
	}
}

func TestAClosedUploadHasTheObjectsAttributes(t *testing.T) {
	b, f := newFakeBucket("b")
	f.attrs = &types.ObjectAttrs{Object: "a", Version: "7", Size: 4, ETag: "e", ContentType: "text/plain"}
	w := b.Upload(context.Background(), "a")
	if w.Attrs() != nil {
		t.Errorf("attrs before Close = %+v, want nil", w.Attrs())
	}
	if _, err := io.WriteString(w, "data"); err != nil {
		t.Fatal(err)
	}
	if err := w.Close(); err != nil {
		t.Fatal(err)
	}
	want := ObjectAttrs{Name: "a", Version: "7", Size: 4, ETag: "e", ContentType: "text/plain", Metadata: map[string]string{}}
	if got := w.Attrs(); got == nil || !reflect.DeepEqual(*got, want) {
		t.Errorf("attrs = %+v, want %+v", got, want)
	}
}

func TestAFailedUploadHasNoAttributes(t *testing.T) {
	b, _ := newFakeBucket("b")
	w := b.Upload(context.Background(), "a", WithUploadAttrs(UploadAttrs{StorageClass: "warmish"}))
	if err := w.Close(); err == nil {
		t.Fatal("Close succeeded with an unknown storage class")
	}
	if w.Attrs() != nil {
		t.Errorf("attrs = %+v, want nil", w.Attrs())
	}
}

// A download frees what it holds when closed, however its reads ended: after
// reading to the end, as io.ReadAll does, Close reports nil like any
// io.ReadCloser, and after a failed read it reports that failure.
func TestClosingADownloadFreesItAfterAnyRead(t *testing.T) {
	d := &fakeDownloader{r: strings.NewReader("data")}
	r := &Reader{r: d}
	if b, err := io.ReadAll(r); err != nil || string(b) != "data" {
		t.Fatalf("ReadAll = %q, %v", b, err)
	}
	if err := r.Close(); err != nil {
		t.Errorf("Close after reading to the end = %v, want nil", err)
	}
	if d.closes != 1 {
		t.Errorf("Close after reading to the end closed the download %d times, want once", d.closes)
	}

	failed := errors.New("connection reset")
	d = &fakeDownloader{r: strings.NewReader("da"), err: failed}
	r = &Reader{r: d}
	if _, err := io.ReadAll(r); !errors.Is(err, failed) {
		t.Fatalf("ReadAll = %v, want %v", err, failed)
	}
	if err := r.Close(); !errors.Is(err, failed) {
		t.Errorf("Close after a failed read = %v, want %v", err, failed)
	}
	if d.closes != 1 {
		t.Errorf("Close after a failed read closed the download %d times, want once", d.closes)
	}

	// A download that never started has nothing to free.
	b, _ := newFakeBucket("b")
	r = b.Download(context.Background(), "a", WithRange(-1, 1))
	if err := r.Close(); !errors.Is(err, ErrInvalidArgument) {
		t.Errorf("Close of a download that never started = %v, want ErrInvalidArgument", err)
	}
}

// A download is answered before it returns: the reader says what the answer
// says of the object, with the revision an if-match precondition takes.
func TestADownloadSaysWhatItReads(t *testing.T) {
	ctx := context.Background()
	b, f := newFakeBucket("b")
	written := time.Date(2026, 11, 24, 12, 0, 0, 0, time.UTC)
	f.data = "0123456789"
	f.info = types.DownloadInfo{
		Revision:     types.Revision{ETag: "etag-1", Version: "1"},
		Size:         10,
		ContentType:  "application/json",
		LastModified: written,
	}

	r := b.Download(ctx, "state.json", WithVersion("1"))
	if err := r.Err(); err != nil {
		t.Fatal(err)
	}
	if r.Size() != 10 || r.ContentType() != "application/json" || !r.LastModified().Equal(written) {
		t.Errorf("reader = size %d, type %q, modified %v", r.Size(), r.ContentType(), r.LastModified())
	}
	// The same revision as the object's attributes give, and not the zero one.
	attrs, err := b.Attrs(ctx, "state.json")
	if err != nil {
		t.Fatal(err)
	}
	if rev := r.Revision(); rev.IsZero() || !rev.Equal(attrs.Revision()) {
		t.Errorf("the download's revision = %+v, want the attributes' %+v", rev, attrs.Revision())
	}
	if data, err := io.ReadAll(r); err != nil || string(data) != "0123456789" {
		t.Errorf("ReadAll = %q, %v", data, err)
	}
	if err := r.Close(); err != nil {
		t.Error(err)
	}
	if d := f.downloads[0]; d.Object != "state.json" || d.Version != "1" || d.Range != nil {
		t.Errorf("download = %+v", d)
	}

	// It is what a write over what was read is conditioned on.
	w := b.UploadIfMatch(ctx, "state.json", r.Revision())
	io.WriteString(w, "next")
	if err := w.Close(); err != nil {
		t.Fatal(err)
	}
	if pre := f.uploads[0].Pre.IfMatch; pre == nil || *pre != (types.Revision{ETag: "etag-1", Version: "1"}) {
		t.Errorf("the upload's if-match = %+v, want the download's revision", pre)
	}

	// A missing object is known as soon as Download returns, before any Read,
	// and such a reader says nothing of the object.
	f.downloadErr = ErrObjectNotFound
	r = b.Download(ctx, "nothing")
	if err := r.Err(); !errors.Is(err, ErrObjectNotFound) {
		t.Errorf("Err of a download of a missing object = %v, want ErrObjectNotFound", err)
	}
	if !r.Revision().IsZero() || r.Size() != 0 || r.ContentType() != "" || !r.LastModified().IsZero() {
		t.Errorf("a failed download says of the object: %+v, %d, %q, %v", r.Revision(), r.Size(), r.ContentType(), r.LastModified())
	}
	if _, err := r.Read(make([]byte, 1)); !errors.Is(err, ErrObjectNotFound) {
		t.Errorf("Read = %v, want ErrObjectNotFound", err)
	}
	if err := r.Close(); !errors.Is(err, ErrObjectNotFound) {
		t.Errorf("Close = %v, want ErrObjectNotFound", err)
	}
}

func TestDownloadReturnsBeforeTheProviderAnswers(t *testing.T) {
	ctx := context.Background()
	b, f := newFakeBucket("b")
	f.data, f.info.Size = "hello", 5
	f.hold = make(chan struct{})

	// Download itself waits for nothing: the provider has not answered.
	r := b.Download(ctx, "a")

	// What the answer says, and the bytes, wait for it.
	size := make(chan int64, 1)
	go func() { size <- r.Size() }()
	select {
	case got := <-size:
		t.Fatalf("Size = %d before the provider answered", got)
	case <-time.After(50 * time.Millisecond):
	}
	close(f.hold)
	select {
	case got := <-size:
		if got != 5 {
			t.Errorf("Size = %d, want 5", got)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("Size still waits after the provider answered")
	}
	if data, err := io.ReadAll(r); err != nil || string(data) != "hello" {
		t.Errorf("ReadAll = %q, %v", data, err)
	}
	if err := r.Close(); err != nil {
		t.Error(err)
	}

	// A failure is the answer too, and every method has it. Closed before
	// the answer, the reader waits for it and has nothing left to release.
	f.hold, f.downloadErr = make(chan struct{}), ErrObjectNotFound
	r = b.Download(ctx, "missing")
	closed := make(chan error, 1)
	go func() { closed <- r.Close() }()
	select {
	case err := <-closed:
		t.Fatalf("Close = %v before the provider answered", err)
	case <-time.After(50 * time.Millisecond):
	}
	close(f.hold)
	if err := <-closed; !errors.Is(err, ErrObjectNotFound) {
		t.Errorf("Close = %v, want ErrObjectNotFound", err)
	}
	if err := r.Err(); !errors.Is(err, ErrObjectNotFound) {
		t.Errorf("Err = %v, want ErrObjectNotFound", err)
	}
	if !r.Revision().IsZero() || r.Size() != 0 {
		t.Errorf("a failed download says of an object: %+v, %d", r.Revision(), r.Size())
	}
	if _, err := r.Read(make([]byte, 1)); !errors.Is(err, ErrObjectNotFound) {
		t.Errorf("Read = %v, want ErrObjectNotFound", err)
	}
}

func TestADownloadsRangeIsSentOrRefused(t *testing.T) {
	ctx := context.Background()
	b, f := newFakeBucket("b")
	for _, opt := range []DownloadOption{WithRange(2, 3), WithRangeFrom(7), WithRangeLast(4)} {
		if err := b.Download(ctx, "a", opt).Close(); err != nil {
			t.Fatal(err)
		}
	}
	want := []types.ByteRange{{Offset: 2, Length: 3}, {Offset: 7, Length: -1}, {Length: 4, FromEnd: true}}
	for i, d := range f.downloads {
		if d.Range == nil || *d.Range != want[i] {
			t.Errorf("download %d's range = %+v, want %+v", i, d.Range, want[i])
		}
	}
	// A range that holds nothing, or starts before the object, is refused
	// without a request.
	for name, opt := range map[string]DownloadOption{
		"no bytes":            WithRange(0, 0),
		"a negative offset":   WithRangeFrom(-1),
		"the last none":       WithRangeLast(0),
		"the last minus four": WithRangeLast(-4),
	} {
		if err := b.Download(ctx, "a", opt).Err(); !errors.Is(err, ErrInvalidArgument) {
			t.Errorf("%s: Err = %v, want ErrInvalidArgument", name, err)
		}
	}
	if len(f.downloads) != 3 {
		t.Errorf("downloads = %d, want the three valid ones", len(f.downloads))
	}
}

func TestRevisionsAreEqualByWhatTheyName(t *testing.T) {
	rev := func(etag, version string) Revision { return Revision{etag: etag, version: version} }
	equal := []([2]Revision){
		// The same version, its ETag worded two ways.
		{rev("CJ", "7"), rev(`"abc"`, "7")},
		// No version on either side, or on one: the ETag decides.
		{rev("abc", ""), rev("abc", "")},
		{rev("abc", "7"), rev("abc", "")},
		{{}, {}},
	}
	for _, p := range equal {
		if !p[0].Equal(p[1]) || !p[1].Equal(p[0]) {
			t.Errorf("%+v and %+v are not equal", p[0], p[1])
		}
	}
	different := []([2]Revision){
		{rev("CJ", "7"), rev("CJ", "8")},
		{rev("abc", ""), rev("abd", "")},
		{rev("abc", "7"), {}},
	}
	for _, p := range different {
		if p[0].Equal(p[1]) || p[1].Equal(p[0]) {
			t.Errorf("%+v and %+v are equal", p[0], p[1])
		}
	}
	if !(Revision{}).IsZero() || rev("e", "").IsZero() || rev("", "1").IsZero() {
		t.Error("IsZero is true of the zero Revision alone")
	}
	var none *ObjectAttrs
	if !none.Revision().IsZero() {
		t.Error("nil attributes have a revision")
	}
}

func TestUploadIfMatchSendsTheRevision(t *testing.T) {
	b, f := newFakeBucket("b")
	seen := (&ObjectAttrs{ETag: "etag-0", Version: "7"}).Revision()
	w := b.UploadIfMatch(context.Background(), "state.json", seen,
		WithUploadAttrs(UploadAttrs{ContentType: "application/json"}))
	if _, err := io.WriteString(w, "{}"); err != nil {
		t.Fatal(err)
	}
	if err := w.Close(); err != nil {
		t.Fatal(err)
	}
	want := types.UploadData{
		Ctx:    context.Background(),
		Object: "state.json",
		Attrs:  types.UploadAttrs{ContentType: "application/json"},
		Pre:    types.Preconditions{IfMatch: &types.Revision{ETag: "etag-0", Version: "7"}},
	}
	if len(f.uploads) != 1 || !reflect.DeepEqual(f.uploads[0], want) {
		t.Errorf("uploads = %+v, want %+v", f.uploads, want)
	}
}

func TestUploadIfMatchRefusesNotExistsAndNoRevision(t *testing.T) {
	b, f := newFakeBucket("b")
	seen := (&ObjectAttrs{ETag: "e", Version: "1"}).Revision()
	cases := map[string]*Writer{
		"not exists":  b.UploadIfMatch(context.Background(), "a", seen, WithPreconditions(Preconditions{NotExists: true})),
		"no revision": b.UploadIfMatch(context.Background(), "a", Revision{}),
	}
	for name, w := range cases {
		if _, err := io.WriteString(w, "data"); !errors.Is(err, ErrInvalidArgument) {
			t.Errorf("%s: Write = %v, want an invalid argument", name, err)
		}
		if err := w.Close(); !errors.Is(err, ErrInvalidArgument) {
			t.Errorf("%s: Close = %v, want an invalid argument", name, err)
		}
	}
	if len(f.uploads) != 0 {
		t.Errorf("uploaded: %+v", f.uploads)
	}
}

func TestAnUploadRefusesAnUnknownStorageClass(t *testing.T) {
	b, f := newFakeBucket("b")
	w := b.Upload(context.Background(), "a", WithUploadAttrs(UploadAttrs{StorageClass: "glacier"}))
	if err := w.Close(); !errors.Is(err, ErrInvalidArgument) || !strings.Contains(err.Error(), "glacier") {
		t.Errorf("Close = %v, want an invalid argument naming the class", err)
	}
	if len(f.uploads) != 0 {
		t.Errorf("uploaded with an unknown class: %+v", f.uploads)
	}
}

func TestRemoveIfMatchSendsTheRevision(t *testing.T) {
	b, f := newFakeBucket("b")
	seen := (&ObjectAttrs{ETag: "e", Version: "9"}).Revision()
	if err := b.RemoveIfMatch(context.Background(), "lock.json", seen); err != nil {
		t.Fatal(err)
	}
	if r := f.removes[0]; r.IfMatch == nil || *r.IfMatch != (types.Revision{ETag: "e", Version: "9"}) || r.Version != "" {
		t.Errorf("remove = %+v, want the if-match revision", r)
	}
	if err := b.Remove(context.Background(), "x", WithVersion("3")); err != nil {
		t.Fatal(err)
	}
	if r := f.removes[1]; r.IfMatch != nil || r.Version != "3" {
		t.Errorf("remove = %+v, want the version and no if-match revision", r)
	}
	if err := b.RemoveIfMatch(context.Background(), "x", Revision{}); !errors.Is(err, ErrInvalidArgument) {
		t.Errorf("RemoveIfMatch without a revision = %v, want an invalid argument", err)
	}
	if len(f.removes) != 2 {
		t.Errorf("removes = %+v, want two", f.removes)
	}
}

func TestUpdateAttrsSendsWhatChanges(t *testing.T) {
	b, f := newFakeBucket("b")
	noStore, empty := "no-store", ""
	seen := (&ObjectAttrs{ETag: "e", Version: "4"}).Revision()
	_, err := b.UpdateAttrs(context.Background(), "a.pdf",
		UpdateAttrs{CacheControl: &noStore, ContentDisposition: &empty, Metadata: map[string]string{}},
		WithVersion("4"), WithIfMatch(seen))
	if err != nil {
		t.Fatal(err)
	}
	u := f.updates[0]
	if u.ContentType != nil || *u.CacheControl != "no-store" || *u.ContentDisposition != "" {
		t.Errorf("update = %+v, want the cache control set and the disposition cleared", u)
	}
	if u.Metadata == nil || len(u.Metadata) != 0 {
		t.Errorf("metadata = %#v, want an empty map that clears it", u.Metadata)
	}
	if u.Version != "4" || u.IfMatch == nil || u.IfMatch.ETag != "e" {
		t.Errorf("update = %+v, want the version and the if-match revision", u)
	}

	if _, err := b.UpdateAttrs(context.Background(), "a", UpdateAttrs{}, WithIfMatch(Revision{})); !errors.Is(err, ErrInvalidArgument) {
		t.Errorf("UpdateAttrs with a zero revision = %v, want an invalid argument", err)
	}
	if len(f.updates) != 1 {
		t.Errorf("updates = %+v, want one", f.updates)
	}
}

func TestExtendRetentionNeedsATime(t *testing.T) {
	b, f := newFakeBucket("b")
	until := time.Date(2034, 1, 1, 0, 0, 0, 0, time.UTC)
	if _, err := b.ExtendRetention(context.Background(), "case-42.pdf", until, WithVersion("2")); err != nil {
		t.Fatal(err)
	}
	if e := f.extends[0]; e.Object != "case-42.pdf" || !e.Until.Equal(until) || e.Version != "2" {
		t.Errorf("extend = %+v", e)
	}
	if _, err := b.ExtendRetention(context.Background(), "a", time.Time{}); !errors.Is(err, ErrInvalidArgument) {
		t.Errorf("ExtendRetention with no time = %v, want an invalid argument", err)
	}
}

func TestListPassesTheDelimiterAndMarksPrefixes(t *testing.T) {
	b, f := newFakeBucket("b")
	written := time.Date(2026, 11, 24, 12, 0, 0, 0, time.UTC)
	f.entries = []*types.ListEntry{
		{Object: "users/42/a.png", Size: 3, ETag: "e", LastModified: written},
		{Object: "users/42/photos/", IsPrefix: true},
	}
	var got []ListEntry
	for e, err := range b.List(context.Background(), &Query{Prefix: "users/42/", Delimiter: "/", Limit: 10}) {
		if err != nil {
			t.Fatal(err)
		}
		got = append(got, *e)
	}
	want := []ListEntry{{Name: "users/42/a.png", Size: 3, ETag: "e", LastModified: written}, {Name: "users/42/photos/", IsPrefix: true}}
	if !reflect.DeepEqual(got, want) {
		t.Errorf("entries = %+v, want %+v", got, want)
	}
	if l := f.lists[0]; l.Prefix != "users/42/" || l.Delimiter != "/" || *l.Limit != 10 {
		t.Errorf("list = %+v", l)
	}
}

func TestListGoesOnAfterAnErrorTheCallerSkips(t *testing.T) {
	b, f := newFakeBucket("b")
	f.listErr = errors.New("page failed")
	f.entries = []*types.ListEntry{{Object: "a"}}
	var errs, entries int
	for e, err := range b.List(context.Background(), nil) {
		if err != nil {
			errs++
			continue
		}
		entries++
		_ = e.Name
	}
	if errs != 1 || entries != 1 {
		t.Errorf("errors, entries = %d, %d; want 1, 1", errs, entries)
	}
}

func TestListVersionsMapsVersionsAndRefusesADelimiter(t *testing.T) {
	b, f := newFakeBucket("b")
	written := time.UnixMilli(1730000000000)
	f.versions = []*types.ObjectVersion{
		{Object: "a", Version: "2", Size: 1, ETag: "e2", Latest: true, LastModified: written},
		{Object: "a", Version: "1", Size: 1, ETag: "e1"},
	}
	var got []ObjectVersion
	for v, err := range b.ListVersions(context.Background(), &Query{Prefix: "a"}) {
		if err != nil {
			t.Fatal(err)
		}
		got = append(got, *v)
	}
	want := []ObjectVersion{
		{Name: "a", Version: "2", Size: 1, ETag: "e2", Latest: true, LastModified: written},
		{Name: "a", Version: "1", Size: 1, ETag: "e1"},
	}
	if !reflect.DeepEqual(got, want) {
		t.Errorf("versions = %+v, want %+v", got, want)
	}

	for _, err := range b.ListVersions(context.Background(), &Query{Delimiter: "/"}) {
		if !errors.Is(err, ErrInvalidArgument) {
			t.Errorf("ListVersions with a delimiter = %v, want an invalid argument", err)
		}
	}
}

func TestAttrsHaveTheNewFields(t *testing.T) {
	b, f := newFakeBucket("b")
	written, until := time.UnixMilli(1730000000000), time.UnixMilli(1990000000000)
	f.attrs = &types.ObjectAttrs{
		Object: "a", CacheControl: "no-store", ContentDisposition: "inline",
		LastModified: written, StorageClass: "auto", RetainUntil: until,
	}
	attrs, err := b.Attrs(context.Background(), "a")
	if err != nil {
		t.Fatal(err)
	}
	want := ObjectAttrs{
		Name: "a", CacheControl: "no-store", ContentDisposition: "inline", Metadata: map[string]string{},
		LastModified: written, StorageClass: StorageAuto, RetainUntil: until,
	}
	if !reflect.DeepEqual(*attrs, want) {
		t.Errorf("attrs = %+v, want %+v", *attrs, want)
	}
}

func TestTheCoresErrorsMapToThePackagesErrors(t *testing.T) {
	if err := mapObjErr(sdkcore.ErrObjectRetained); err != ErrObjectRetained {
		t.Errorf("retained maps to %v", err)
	}
	err := mapObjErr(&sdkcore.InvalidArgumentError{Msg: "metadata is 3000 bytes"})
	if !errors.Is(err, ErrInvalidArgument) || !strings.Contains(err.Error(), "metadata is 3000 bytes") {
		t.Errorf("invalid argument maps to %v, want ErrInvalidArgument with the core's reason", err)
	}
}

// Canceling an upload's context aborts it, as Upload says: nothing more is
// written, and Close returns the context's error rather than complete it.
func TestACanceledContextAbortsTheUpload(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	w := NewBucket("invoices", BucketConfig{}).Upload(ctx, "a")
	io.WriteString(w, "partial")
	cancel()
	if _, err := io.WriteString(w, "more"); !errors.Is(err, context.Canceled) {
		t.Errorf("Write after cancel = %v, want context.Canceled", err)
	}
	if err := w.Close(); !errors.Is(err, context.Canceled) {
		t.Errorf("Close after cancel = %v, want context.Canceled", err)
	}
	// The abort freed the upload once; closing again, as a deferred Close
	// does, reports the same error instead of aborting it a second time.
	if err := w.Close(); !errors.Is(err, context.Canceled) {
		t.Errorf("Close again after cancel = %v, want context.Canceled", err)
	}
	w.Abort(nil)
}

// The core checks these arguments before it sends anything, so they show that
// each operation's options reach it.
func TestTheCoreRefusesInvalidArguments(t *testing.T) {
	ctx := context.Background()
	invoices := NewBucket("invoices", BucketConfig{})
	badMetadata := map[string]string{"Owner": "42"}

	upload := func(opts ...UploadOption) error {
		w := invoices.Upload(ctx, "a", opts...)
		if _, err := io.WriteString(w, "data"); err != nil {
			w.Abort(err)
			return err
		}
		return w.Close()
	}
	update := func(attrs UpdateAttrs) error {
		_, err := invoices.UpdateAttrs(ctx, "a", attrs)
		return err
	}
	cases := map[string]struct {
		err    error
		reason string
	}{
		"upload metadata": {upload(WithUploadAttrs(UploadAttrs{Metadata: badMetadata})), "metadata key"},
		"upload auto":     {upload(WithUploadAttrs(UploadAttrs{StorageClass: StorageAuto})), "auto"},
		"update metadata": {update(UpdateAttrs{Metadata: badMetadata}), "metadata key"},
	}
	for name, c := range cases {
		if !errors.Is(c.err, ErrInvalidArgument) || !strings.Contains(c.err.Error(), c.reason) {
			t.Errorf("%s: %v, want an invalid argument saying %q", name, c.err, c.reason)
		}
	}
}

// A writer or reader that has ended frees the core's handle once: closing it
// again, or writing or reading after, reports how it ended instead of handing
// the core a freed handle (as `defer w.Close()` after an Abort does).
func TestAnEndedUploadOrDownloadCanBeClosedAgain(t *testing.T) {
	ctx := context.Background()
	invoices := NewBucket("invoices", BucketConfig{})
	// Uploads that take the memory of the handle just freed, which a second
	// free would then free from under them.
	churn := func() {
		for range 20 {
			w := invoices.Upload(ctx, "churn")
			io.WriteString(w, "x")
			w.Close()
		}
	}

	for range 10 {
		w := invoices.Upload(ctx, "a")
		io.WriteString(w, "data")
		closed := w.Close()
		churn()
		if err := w.Close(); err != closed {
			t.Fatalf("Close again = %v, want %v as the first Close", err, closed)
		}
		if _, err := w.Write([]byte("more")); err == nil {
			t.Fatal("Write after Close succeeded")
		}
		w.Abort(nil)

		w = invoices.Upload(ctx, "a")
		io.WriteString(w, "data")
		aborted := errors.New("producer failed")
		w.Abort(aborted)
		churn()
		if err := w.Close(); !errors.Is(err, aborted) {
			t.Fatalf("Close after Abort = %v, want the abort's error", err)
		}
		if _, err := w.Write([]byte("more")); !errors.Is(err, aborted) {
			t.Fatalf("Write after Abort = %v, want the abort's error", err)
		}
		w.Abort(aborted)

		// A download is answered before it returns, so without an emulator
		// it never starts, and has nothing to free: closing it reports why,
		// each time. With one it holds a handle, freed once.
		r := invoices.Download(ctx, "a")
		opened := r.Err()
		if (opened == nil) != (emulator != "") {
			t.Fatalf("Download = %v, with the emulator at %q", opened, emulator)
		}
		if err := r.Close(); err != opened {
			t.Fatalf("Close = %v, want %v as the download reported", err, opened)
		}
		churn()
		if err := r.Close(); err != opened {
			t.Fatalf("Close again = %v, want %v", err, opened)
		}
		if _, err := r.Read(make([]byte, 8)); err == nil {
			t.Fatal("Read after Close succeeded")
		}
	}
}

// ---------------------------------------------------------------------------
// End to end, against the GCS emulator in ENCORE_TEST_GCS_ENDPOINT.
// ---------------------------------------------------------------------------

func needEmulator(t *testing.T) {
	t.Helper()
	if emulator == "" {
		t.Skip("ENCORE_TEST_GCS_ENDPOINT is not set")
	}
}

// upload writes data to object and returns its attributes.
func upload(t *testing.T, b *Bucket, object, data string, opts ...UploadOption) *ObjectAttrs {
	t.Helper()
	ctx := context.Background()
	w := b.Upload(ctx, object, opts...)
	if _, err := io.WriteString(w, data); err != nil {
		t.Fatal(err)
	}
	if err := w.Close(); err != nil {
		t.Fatalf("upload %s: %v", object, err)
	}
	attrs, err := b.Attrs(ctx, object)
	if err != nil {
		t.Fatal(err)
	}
	if got := w.Attrs(); got == nil || got.Version != attrs.Version || got.ETag != attrs.ETag || got.Size != attrs.Size {
		t.Errorf("the writer's attrs = %+v, want those of %+v", got, attrs)
	}
	return attrs
}

func TestE2EAttributesSurviveUpload(t *testing.T) {
	needEmulator(t)
	invoices := NewBucket("invoices", BucketConfig{})
	name := "e2e/attrs/" + time.Now().Format("150405.000000")

	attrs := upload(t, invoices, name, "pdf", WithUploadAttrs(UploadAttrs{
		ContentType:        "application/pdf",
		CacheControl:       "public, max-age=3600",
		ContentDisposition: `attachment; filename="invoice.pdf"`,
		Metadata:           map[string]string{"owner": "42"},
		StorageClass:       StorageCold,
	}))
	if attrs.CacheControl != "public, max-age=3600" || attrs.ContentDisposition != `attachment; filename="invoice.pdf"` ||
		!maps.Equal(attrs.Metadata, map[string]string{"owner": "42"}) || attrs.StorageClass != StorageCold ||
		attrs.LastModified.IsZero() {
		t.Errorf("uploaded attrs = %+v", attrs)
	}
}

func TestE2EUpdateAttrsAndIfMatch(t *testing.T) {
	needEmulator(t)
	ctx := context.Background()
	invoices := NewBucket("invoices", BucketConfig{})
	name := "e2e/update/" + time.Now().Format("150405.000000")

	first := upload(t, invoices, name, "one", WithUploadAttrs(UploadAttrs{
		ContentDisposition: "inline", Metadata: map[string]string{"a": "1"},
	}))
	noStore, empty := "no-store", ""
	updated, err := invoices.UpdateAttrs(ctx, name,
		UpdateAttrs{CacheControl: &noStore, ContentDisposition: &empty, Metadata: map[string]string{"b": "2"}},
		WithIfMatch(first.Revision()))
	if err != nil {
		t.Fatal(err)
	}
	if updated.CacheControl != "no-store" || updated.ContentDisposition != "" || !maps.Equal(updated.Metadata, map[string]string{"b": "2"}) {
		t.Errorf("updated attrs = %+v", updated)
	}

	// UpdateAttrs doesn't break a match: it compares contents.
	w := invoices.UploadIfMatch(ctx, name, first.Revision())
	io.WriteString(w, "two")
	if err := w.Close(); err != nil {
		t.Fatalf("UploadIfMatch over the updated revision = %v", err)
	}
	second, err := invoices.Attrs(ctx, name)
	if err != nil {
		t.Fatal(err)
	}
	w = invoices.UploadIfMatch(ctx, name, first.Revision())
	io.WriteString(w, "stale")
	if err := w.Close(); !errors.Is(err, ErrPreconditionFailed) {
		t.Errorf("UploadIfMatch with a stale revision = %v, want ErrPreconditionFailed", err)
	}
	if err := invoices.RemoveIfMatch(ctx, name, first.Revision()); !errors.Is(err, ErrPreconditionFailed) {
		t.Errorf("RemoveIfMatch with a stale revision = %v, want ErrPreconditionFailed", err)
	}
	if err := invoices.RemoveIfMatch(ctx, name, second.Revision()); err != nil {
		t.Errorf("RemoveIfMatch with the current revision = %v", err)
	}
	if err := invoices.RemoveIfMatch(ctx, name, second.Revision()); !errors.Is(err, ErrPreconditionFailed) {
		t.Errorf("RemoveIfMatch of a removed object = %v, want ErrPreconditionFailed", err)
	}
	if ok, _ := invoices.Exists(ctx, name); ok {
		t.Error("the object still exists")
	}
}

// A download says which revision it reads, and that revision is what a write
// over what was read is conditioned on.
func TestE2EADownloadSaysWhatItReads(t *testing.T) {
	needEmulator(t)
	ctx := context.Background()
	for _, bucket := range []*Bucket{
		NewBucket("invoices", BucketConfig{}),
		NewBucket("versioned", BucketConfig{Versioned: true}),
	} {
		name := "e2e/download/" + time.Now().Format("150405.000000")
		written := upload(t, bucket, name, "0123456789", WithUploadAttrs(UploadAttrs{ContentType: "application/json"}))

		r := bucket.Download(ctx, name)
		if err := r.Err(); err != nil {
			t.Fatal(err)
		}
		if rev := r.Revision(); rev.IsZero() || !rev.Equal(written.Revision()) {
			t.Errorf("the download's revision = %+v, want the attributes' %+v", rev, written.Revision())
		}
		if r.Size() != 10 || r.ContentType() != "application/json" {
			t.Errorf("reader = size %d, type %q", r.Size(), r.ContentType())
		}
		if since := time.Since(r.LastModified()); since < -time.Minute || since > time.Minute {
			t.Errorf("LastModified = %v, want about now", r.LastModified())
		}
		data, err := io.ReadAll(r)
		if err != nil || string(data) != "0123456789" {
			t.Errorf("ReadAll = %q, %v", data, err)
		}
		if err := r.Close(); err != nil {
			t.Error(err)
		}

		// The write over what was read lands, and a second writer who read
		// the same is refused.
		w := bucket.UploadIfMatch(ctx, name, r.Revision())
		io.WriteString(w, "abcdefghijklmno")
		if err := w.Close(); err != nil {
			t.Fatalf("UploadIfMatch with the download's revision = %v", err)
		}
		if w.Attrs().Revision().Equal(r.Revision()) {
			t.Error("the new revision equals the one it replaced")
		}
		w = bucket.UploadIfMatch(ctx, name, r.Revision())
		io.WriteString(w, "late")
		if err := w.Close(); !errors.Is(err, ErrPreconditionFailed) {
			t.Errorf("UploadIfMatch with a stale revision = %v, want ErrPreconditionFailed", err)
		}

		// A range is read of the object as it is: Size is the whole object's.
		read := func(opt DownloadOption) (string, int64) {
			t.Helper()
			r := bucket.Download(ctx, name, opt)
			defer r.Close()
			data, err := io.ReadAll(r)
			if err != nil {
				t.Fatal(err)
			}
			return string(data), r.Size()
		}
		for _, c := range []struct {
			opt  DownloadOption
			want string
		}{
			{WithRange(2, 3), "cde"},
			{WithRangeFrom(12), "mno"},
			{WithRangeLast(4), "lmno"},
			// Asked for more than there is: all of it.
			{WithRangeLast(100), "abcdefghijklmno"},
		} {
			if got, size := read(c.opt); got != c.want || size != 15 {
				t.Errorf("%+v = %q of %d bytes, want %q of 15", c.opt, got, size, c.want)
			}
		}

		// Closed before its end, a download is no trouble for the next.
		if err := bucket.Download(ctx, name).Close(); err != nil {
			t.Error(err)
		}
		if got, _ := read(WithRangeFrom(0)); got != "abcdefghijklmno" {
			t.Errorf("after a download closed unread: %q", got)
		}

		// What is not there is known before any Read.
		if err := bucket.Download(ctx, name+".nothing").Err(); !errors.Is(err, ErrObjectNotFound) {
			t.Errorf("Err of a download of a missing object = %v, want ErrObjectNotFound", err)
		}
		if err := bucket.Download(ctx, name, WithRangeFrom(15)).Err(); !errors.Is(err, ErrInvalidArgument) {
			t.Errorf("Err of a range beyond the object = %v, want ErrInvalidArgument", err)
		}
	}
}

func TestE2EAListingSaysWhenEachObjectWasWritten(t *testing.T) {
	needEmulator(t)
	ctx := context.Background()
	invoices := NewBucket("invoices", BucketConfig{})
	dir := "e2e/listed/" + time.Now().Format("150405.000000") + "/"
	attrs := upload(t, invoices, dir+"a.txt", "x")
	upload(t, invoices, dir+"photos/1.png", "x")
	var objects, prefixes int
	for e, err := range invoices.List(ctx, &Query{Prefix: dir, Delimiter: "/"}) {
		if err != nil {
			t.Fatal(err)
		}
		if e.IsPrefix {
			prefixes++
			if !e.LastModified.IsZero() {
				t.Errorf("the prefix %s has a time: %v", e.Name, e.LastModified)
			}
			continue
		}
		objects++
		// The same moment the object's attributes give.
		if !e.LastModified.Equal(attrs.LastModified) || e.LastModified.IsZero() {
			t.Errorf("%s was written %v by the listing, %v by its attributes", e.Name, e.LastModified, attrs.LastModified)
		}
	}
	if objects != 1 || prefixes != 1 {
		t.Errorf("listed %d objects and %d prefixes, want one of each", objects, prefixes)
	}
}

func TestE2EListWithADelimiter(t *testing.T) {
	needEmulator(t)
	invoices := NewBucket("invoices", BucketConfig{})
	dir := "e2e/list/" + time.Now().Format("150405.000000") + "/"
	for _, name := range []string{"a.txt", "photos/1.png", "photos/2.png", "z.txt"} {
		upload(t, invoices, dir+name, "x")
	}
	var got []string
	for e, err := range invoices.List(context.Background(), &Query{Prefix: dir, Delimiter: "/"}) {
		if err != nil {
			t.Fatal(err)
		}
		name := strings.TrimPrefix(e.Name, dir)
		if e.IsPrefix {
			name += " (prefix)"
		}
		got = append(got, name)
	}
	want := []string{"a.txt", "photos/ (prefix)", "z.txt"}
	if !reflect.DeepEqual(got, want) {
		t.Errorf("listing = %q, want %q", got, want)
	}
}

func TestE2EListVersions(t *testing.T) {
	needEmulator(t)
	ctx := context.Background()
	versioned := NewBucket("versioned", BucketConfig{Versioned: true})
	name := "e2e/versions/" + time.Now().Format("150405.000000")
	first := upload(t, versioned, name, "one")
	second := upload(t, versioned, name, "two")

	var got []ObjectVersion
	for v, err := range versioned.ListVersions(ctx, &Query{Prefix: name}) {
		if err != nil {
			t.Fatal(err)
		}
		got = append(got, *v)
	}
	if len(got) != 2 || got[0].Version != second.Version || !got[0].Latest ||
		got[1].Version != first.Version || got[1].Latest || got[0].LastModified.IsZero() {
		t.Errorf("versions = %+v, want %s (latest) then %s", got, second.Version, first.Version)
	}
}

func TestE2ERetention(t *testing.T) {
	needEmulator(t)
	ctx := context.Background()
	evidence := NewBucket("evidence", BucketConfig{ObjectRetention: true})
	ledger := NewBucket("ledger", BucketConfig{Retention: Retention{Days: 1}})
	name := "e2e/retention/" + time.Now().Format("150405.000000")

	until := time.Now().Add(time.Hour).Truncate(time.Millisecond)
	attrs := upload(t, evidence, name, "case", WithUploadAttrs(UploadAttrs{RetainUntil: until}))
	if !attrs.RetainUntil.Equal(until) {
		t.Errorf("RetainUntil = %v, want %v", attrs.RetainUntil, until)
	}
	if err := evidence.Remove(ctx, name); !errors.Is(err, ErrObjectRetained) {
		t.Errorf("remove of a retained object = %v, want ErrObjectRetained", err)
	}
	if _, err := evidence.ExtendRetention(ctx, name, until.Add(-time.Minute)); !errors.Is(err, ErrInvalidArgument) {
		t.Errorf("shortening the retention = %v, want ErrInvalidArgument", err)
	}
	later := until.Add(24 * time.Hour)
	extended, err := evidence.ExtendRetention(ctx, name, later)
	if err != nil {
		t.Fatal(err)
	}
	if !extended.RetainUntil.Equal(later) {
		t.Errorf("extended RetainUntil = %v, want %v", extended.RetainUntil, later)
	}

	upload(t, ledger, name, "entry")
	if err := ledger.Remove(ctx, name); !errors.Is(err, ErrObjectRetained) {
		t.Errorf("remove within the bucket's retention = %v, want ErrObjectRetained", err)
	}
}
