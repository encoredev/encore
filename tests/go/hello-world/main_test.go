package main

import (
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	"sdk.encore.dev/v2/encoretest"
)

// A user the handler adds is in the test's own database.
func TestAddUser(t *testing.T) {
	ctx := encoretest.Begin(t)
	req := httptest.NewRequestWithContext(ctx, "POST", "/users/grace", nil)
	req.SetPathValue("name", "grace")
	rec := httptest.NewRecorder()
	handleAddUser(rec, req)
	if rec.Code != http.StatusCreated {
		t.Fatalf("POST /users/grace = %d %q", rec.Code, rec.Body)
	}

	var n int
	if err := db.QueryRow(ctx, "SELECT count(*) FROM users WHERE name = $1", "grace").Scan(&n); err != nil {
		t.Fatal(err)
	}
	if n != 1 {
		t.Fatalf("grace is in users %d times, want 1", n)
	}
}

// An object uploaded to the test's own bucket is read back.
func TestUploadAndDownload(t *testing.T) {
	ctx := encoretest.Begin(t)
	put := httptest.NewRequestWithContext(ctx, "PUT", "/files/x.txt", strings.NewReader("hello"))
	put.SetPathValue("name", "x.txt")
	rec := httptest.NewRecorder()
	handleUpload(rec, put)
	if rec.Code != http.StatusCreated {
		t.Fatalf("PUT /files/x.txt = %d %q", rec.Code, rec.Body)
	}

	get := httptest.NewRequestWithContext(ctx, "GET", "/files/x.txt", nil)
	get.SetPathValue("name", "x.txt")
	rec = httptest.NewRecorder()
	handleDownload(rec, get)
	if got := rec.Body.String(); got != "hello" {
		t.Fatalf("GET /files/x.txt = %q, want %q", got, "hello")
	}
}
