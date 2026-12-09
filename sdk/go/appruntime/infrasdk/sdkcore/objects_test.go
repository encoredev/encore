package sdkcore

import (
	"encoding/json/v2"
	"errors"
	"testing"
	"time"
)

// The options as the core's JSON reads them (crates/encore_sdk_core/src/ffi/objects.rs).
func TestObjectOptionsAreTheJSONTheCoreReads(t *testing.T) {
	empty := ""
	cases := map[string]struct {
		v    any
		want string
	}{
		"no upload options": {UploadOptions{}, `{}`},
		"upload options": {
			UploadOptions{
				UploadAttrs: UploadAttrs{
					ContentType: "text/plain", CacheControl: "no-store", ContentDisposition: "inline",
					Metadata: map[string]string{"owner": "42"},
				},
				StorageClass: "cold",
				RetainUntil:  time.UnixMilli(1990000000000),
				IfMatch:      &Revision{ETag: "e", Version: "7"},
			},
			`{"contentType":"text/plain","cacheControl":"no-store","contentDisposition":"inline",` +
				`"metadata":{"owner":"42"},"storageClass":"cold","ifMatch":{"etag":"e","version":"7"},` +
				`"retainUntilMs":1990000000000}`,
		},
		"an update that clears": {
			UpdateAttrs{ContentDisposition: &empty, Metadata: map[string]string{}},
			`{"contentDisposition":"","metadata":{}}`,
		},
		"an update that keeps the metadata": {UpdateAttrs{}, `{}`},
	}
	for name, c := range cases {
		got, err := json.Marshal(c.v)
		if err != nil {
			t.Fatalf("%s: %v", name, err)
		}
		if string(got) != c.want {
			t.Errorf("%s:\n got %s\nwant %s", name, got, c.want)
		}
	}
}

func TestAnInvalidArgumentCarriesTheCoresReason(t *testing.T) {
	err := error(&InvalidArgumentError{Msg: "a signed URL lasts at most 7 days"})
	if !errors.Is(err, ErrInvalidArgument) {
		t.Error("not an ErrInvalidArgument")
	}
	if got, want := err.Error(), "encore: invalid argument: a signed URL lasts at most 7 days"; got != want {
		t.Errorf("Error() = %q, want %q", got, want)
	}
	if got := (&InvalidArgumentError{}).Error(); got != ErrInvalidArgument.Error() {
		t.Errorf("without a reason, Error() = %q", got)
	}
}
