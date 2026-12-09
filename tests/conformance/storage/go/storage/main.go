// Command storage serves the app's API: objects in a versioned bucket and a
// public one, items in a database, and keys in a cache.
package main

import (
	"bytes"
	"context"
	"encoding/json/v2"
	"errors"
	"fmt"
	"io"
	"log"
	"net/http"
	"os"
	"slices"
	"strings"

	"sdk.encore.dev/v2/shutdown"
	"sdk.encore.dev/v2/storage/objects"
	"sdk.encore.dev/v2/storage/postgres"
	"sdk.encore.dev/v2/storage/postgres/sqlerr"
	"sdk.encore.dev/v2/storage/redis"
)

var files = objects.NewBucket("files", objects.BucketConfig{Versioned: true})

var publicFiles = objects.NewBucket("public-files", objects.BucketConfig{Public: true})

var db = postgres.NewDatabase("storage", postgres.DatabaseConfig{
	Migrations: "migrations",
})

var cache = redis.NewDatabase("cache", redis.DatabaseConfig{})

func main() {
	mux := http.NewServeMux()
	mux.HandleFunc("GET /objects", handleListObjects)
	mux.HandleFunc("/objects/{path...}", handleObject)
	mux.HandleFunc("POST /versions/{name}", handleVersions)
	mux.HandleFunc("POST /public/{name}", handlePublic)
	mux.HandleFunc("POST /items/{name}", handleAddItem)
	mux.HandleFunc("GET /items/{name}", handleGetItem)
	mux.HandleFunc("POST /items/{name}/commit", handleCommit)
	mux.HandleFunc("POST /items/{name}/rollback", handleRollback)
	mux.HandleFunc("POST /items/{name}/read-only", handleReadOnly)
	mux.HandleFunc("POST /redis/string", handleString)
	mux.HandleFunc("POST /redis/set-nx", handleSetNX)
	mux.HandleFunc("POST /redis/ttl", handleTTL)
	mux.HandleFunc("POST /redis/list", handleRedisList)
	mux.HandleFunc("POST /redis/hash", handleHash)
	mux.HandleFunc("POST /redis/set", handleSet)
	mux.HandleFunc("POST /redis/sorted-set", handleSortedSet)
	mux.HandleFunc("POST /redis/transaction", handleTransaction)

	srv := &http.Server{Addr: os.Getenv("ENCORE_LISTEN_ADDR"), Handler: mux}
	shutdown.OnShutdown(srv.Shutdown)
	if err := srv.ListenAndServe(); !errors.Is(err, http.ErrServerClosed) {
		log.Fatal(err)
	}
	select {}
}

// handleObject serves /objects/{name} and /objects/{name}/{action}: an
// object's name may have slashes, so its action is told by the last segment.
func handleObject(w http.ResponseWriter, r *http.Request) {
	name, action := r.PathValue("path"), ""
	if i := strings.LastIndex(name, "/"); i >= 0 {
		switch name[i+1:] {
		case "exists", "replace", "replace-stale", "aborted-upload", "signed-download", "signed-upload", "every-byte", "large":
			name, action = name[:i], name[i+1:]
		}
	}
	ctx := r.Context()
	var err error
	switch r.Method + " " + action {
	case "PUT ":
		err = upload(ctx, w, r, name)
	case "GET ":
		err = download(ctx, w, name)
	case "DELETE ":
		err = remove(ctx, w, name)
	case "GET exists":
		err = exists(ctx, w, name)
	case "POST replace":
		err = replace(ctx, w, r, name)
	case "POST replace-stale":
		err = replaceStale(ctx, w, r, name)
	case "POST aborted-upload":
		err = abortedUpload(ctx, w, name)
	case "GET signed-download":
		err = signedDownload(ctx, w, name)
	case "POST signed-upload":
		err = signedUpload(ctx, w, r, name)
	case "POST every-byte":
		err = everyByte(ctx, w, name)
	case "POST large":
		err = large(ctx, w, name)
	default:
		http.NotFound(w, r)
	}
	switch {
	case errors.Is(err, objects.ErrPreconditionFailed):
		writeJSON(w, http.StatusPreconditionFailed, map[string]any{"error": "precondition failed"})
	case err != nil:
		http.Error(w, err.Error(), http.StatusInternalServerError)
	}
}

func upload(ctx context.Context, w http.ResponseWriter, r *http.Request, name string) error {
	opts := []objects.UploadOption{objects.WithUploadAttrs(objects.UploadAttrs{
		ContentType: r.Header.Get("Content-Type"),
	})}
	if r.URL.Query().Get("if_not_exists") == "true" {
		opts = append(opts, objects.WithPreconditions(objects.Preconditions{NotExists: true}))
	}
	attrs, err := write(files.Upload(ctx, name, opts...), r.Body)
	if err != nil {
		return err
	}
	writeJSON(w, http.StatusOK, map[string]any{
		"name":         attrs.Name,
		"size":         attrs.Size,
		"content_type": attrs.ContentType,
		"etag":         attrs.ETag,
		"version":      attrs.Version,
	})
	return nil
}

func download(ctx context.Context, w http.ResponseWriter, name string) error {
	content, err := read(files.Download(ctx, name))
	if errors.Is(err, objects.ErrObjectNotFound) {
		writeJSON(w, http.StatusNotFound, map[string]any{"error": "object not found"})
		return nil
	} else if err != nil {
		return err
	}
	_, _ = w.Write(content)
	return nil
}

func exists(ctx context.Context, w http.ResponseWriter, name string) error {
	ok, err := files.Exists(ctx, name)
	if err != nil {
		return err
	}
	writeJSON(w, http.StatusOK, map[string]any{"exists": ok})
	return nil
}

func handleListObjects(w http.ResponseWriter, r *http.Request) {
	list := []map[string]any{}
	for entry, err := range files.List(r.Context(), &objects.Query{Prefix: r.URL.Query().Get("prefix")}) {
		if err != nil {
			http.Error(w, err.Error(), http.StatusInternalServerError)
			return
		}
		list = append(list, map[string]any{"name": entry.Name, "size": entry.Size})
	}
	writeJSON(w, http.StatusOK, map[string]any{"objects": list})
}

func replace(ctx context.Context, w http.ResponseWriter, r *http.Request, name string) error {
	attrs, err := files.Attrs(ctx, name)
	if err != nil {
		return err
	}
	if _, err := write(files.UploadIfMatch(ctx, name, attrs.Revision()), r.Body); err != nil {
		return err
	}
	writeJSON(w, http.StatusOK, map[string]any{"replaced": true})
	return nil
}

// replaceStale changes the object after reading its attributes, so that the
// upload if-match them fails.
func replaceStale(ctx context.Context, w http.ResponseWriter, r *http.Request, name string) error {
	attrs, err := files.Attrs(ctx, name)
	if err != nil {
		return err
	}
	if _, err := write(files.Upload(ctx, name), strings.NewReader("changed")); err != nil {
		return err
	}
	if _, err := write(files.UploadIfMatch(ctx, name, attrs.Revision()), r.Body); err != nil {
		return err
	}
	return errors.New("the stale upload succeeded")
}

// abortedUpload starts an upload to the object, writes partial 10 000 times
// to it, more than an upload holds before it sends, and aborts it with
// Writer.Abort, which leaves the object as it was.
func abortedUpload(ctx context.Context, w http.ResponseWriter, name string) error {
	writer := files.Upload(ctx, name)
	if _, err := writer.Write(bytes.Repeat([]byte("partial"), 10_000)); err != nil {
		writer.Abort(err)
		return err
	}
	writer.Abort(errors.New("aborted on purpose"))
	writeJSON(w, http.StatusOK, map[string]any{"aborted": true})
	return nil
}

// everyByte uploads each byte value once, 0 to 255, and reads it back.
func everyByte(ctx context.Context, w http.ResponseWriter, name string) error {
	content := make([]byte, 256)
	for i := range content {
		content[i] = byte(i)
	}
	if _, err := write(files.Upload(ctx, name), bytes.NewReader(content)); err != nil {
		return err
	}
	return readBack(ctx, w, name, content)
}

// large streams 9 MiB and 17 bytes to the object, 64 KiB at a time, more
// than one part of an upload made in parts (8 MiB each, on S3), and reads it
// back. Byte i is i % 251, so that no part repeats another.
func large(ctx context.Context, w http.ResponseWriter, name string) error {
	content := make([]byte, 9<<20+17)
	for i := range content {
		content[i] = byte(i % 251)
	}
	writer := files.Upload(ctx, name)
	for chunk := range slices.Chunk(content, 64<<10) {
		if _, err := writer.Write(chunk); err != nil {
			writer.Abort(err)
			return err
		}
	}
	if err := writer.Close(); err != nil {
		return err
	}
	return readBack(ctx, w, name, content)
}

// readBack downloads the object, and answers its size and whether it holds
// content.
func readBack(ctx context.Context, w http.ResponseWriter, name string, content []byte) error {
	got, err := read(files.Download(ctx, name))
	if err != nil {
		return err
	}
	writeJSON(w, http.StatusOK, map[string]any{"size": len(got), "same": bytes.Equal(got, content)})
	return nil
}

func remove(ctx context.Context, w http.ResponseWriter, name string) error {
	attrs, err := files.Attrs(ctx, name)
	if err != nil {
		return err
	}
	if err := files.RemoveIfMatch(ctx, name, attrs.Revision()); err != nil {
		return err
	}
	writeJSON(w, http.StatusOK, map[string]any{"removed": name})
	return nil
}

func signedDownload(ctx context.Context, w http.ResponseWriter, name string) error {
	signed, err := files.SignedDownloadURL(ctx, name)
	if err != nil {
		return err
	}
	content, err := fetch(ctx, http.MethodGet, signed.URL, nil)
	if err != nil {
		return err
	}
	writeJSON(w, http.StatusOK, map[string]any{"content": string(content)})
	return nil
}

func signedUpload(ctx context.Context, w http.ResponseWriter, r *http.Request, name string) error {
	body, err := io.ReadAll(r.Body)
	if err != nil {
		return err
	}
	signed, err := files.SignedUploadURL(ctx, name)
	if err != nil {
		return err
	}
	if _, err := fetch(ctx, http.MethodPut, signed.URL, bytes.NewReader(body)); err != nil {
		return err
	}
	content, err := read(files.Download(ctx, name))
	if err != nil {
		return err
	}
	writeJSON(w, http.StatusOK, map[string]any{"content": string(content)})
	return nil
}

func handleVersions(w http.ResponseWriter, r *http.Request) {
	ctx, name := r.Context(), r.PathValue("name")
	current, first, err := func() ([]byte, []byte, error) {
		attrs, err := write(files.Upload(ctx, name), strings.NewReader("first"))
		if err != nil {
			return nil, nil, err
		}
		if _, err := write(files.Upload(ctx, name), strings.NewReader("second")); err != nil {
			return nil, nil, err
		}
		current, err := read(files.Download(ctx, name))
		if err != nil {
			return nil, nil, err
		}
		first, err := read(files.Download(ctx, name, objects.WithVersion(attrs.Version)))
		return current, first, err
	}()
	if err != nil {
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{"current": string(current), "first": string(first)})
}

func handlePublic(w http.ResponseWriter, r *http.Request) {
	ctx, name := r.Context(), r.PathValue("name")
	if _, err := write(publicFiles.Upload(ctx, name), r.Body); err != nil {
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	content, err := fetch(ctx, http.MethodGet, publicFiles.PublicURL(name).String(), nil)
	if err != nil {
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{"content": string(content)})
}

func handleAddItem(w http.ResponseWriter, r *http.Request) {
	name := r.PathValue("name")
	_, err := db.Exec(r.Context(), "INSERT INTO items (name) VALUES ($1)", name)
	switch {
	case postgres.ErrCode(err) == sqlerr.UniqueViolation:
		writeJSON(w, http.StatusConflict, map[string]any{"error": "already exists"})
	case err != nil:
		http.Error(w, err.Error(), http.StatusInternalServerError)
	default:
		writeJSON(w, http.StatusOK, map[string]any{"added": name})
	}
}

func handleGetItem(w http.ResponseWriter, r *http.Request) {
	var name string
	err := db.QueryRow(r.Context(), "SELECT name FROM items WHERE name = $1", r.PathValue("name")).Scan(&name)
	switch {
	case errors.Is(err, postgres.ErrNoRows):
		writeJSON(w, http.StatusNotFound, map[string]any{"error": "item not found"})
	case err != nil:
		http.Error(w, err.Error(), http.StatusInternalServerError)
	default:
		writeJSON(w, http.StatusOK, map[string]any{"name": name})
	}
}

func handleCommit(w http.ResponseWriter, r *http.Request) {
	ctx, name := r.Context(), r.PathValue("name")
	err := func() error {
		tx, err := db.Begin(ctx)
		if err != nil {
			return err
		}
		defer tx.Rollback()
		for _, item := range []string{name + "-1", name + "-2"} {
			if _, err := tx.Exec(ctx, "INSERT INTO items (name) VALUES ($1)", item); err != nil {
				return err
			}
		}
		return tx.Commit()
	}()
	if err != nil {
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{"committed": 2})
}

func handleRollback(w http.ResponseWriter, r *http.Request) {
	ctx := r.Context()
	err := func() error {
		tx, err := db.Begin(ctx)
		if err != nil {
			return err
		}
		if _, err := tx.Exec(ctx, "INSERT INTO items (name) VALUES ($1)", r.PathValue("name")); err != nil {
			tx.Rollback()
			return err
		}
		return tx.Rollback()
	}()
	if err != nil {
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{"rolled_back": true})
}

func handleReadOnly(w http.ResponseWriter, r *http.Request) {
	_, err := db.Read().Exec(r.Context(), "INSERT INTO items (name) VALUES ($1)", r.PathValue("name"))
	if err == nil {
		http.Error(w, "the insert through a read handle succeeded", http.StatusInternalServerError)
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{"code": postgres.ErrCode(err)})
}

func handleString(w http.ResponseWriter, r *http.Request) {
	ctx := r.Context()
	if err := cache.String.Set(ctx, "s", "hello"); err != nil {
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	value, err := cache.String.Get(ctx, "s").Text()
	if err != nil {
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	missing := cache.String.Get(ctx, "missing-key")
	if err := missing.Err(); err != nil {
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	var missingValue *string
	if !missing.IsNil() {
		text, _ := missing.Text()
		missingValue = &text
	}
	writeJSON(w, http.StatusOK, map[string]any{"value": value, "missing": missingValue})
}

func handleSetNX(w http.ResponseWriter, r *http.Request) {
	ctx := r.Context()
	first, err1 := cache.String.SetNx(ctx, "nx", "1")
	second, err2 := cache.String.SetNx(ctx, "nx", "2")
	if err := errors.Join(err1, err2); err != nil {
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{"first": first, "second": second})
}

func handleTTL(w http.ResponseWriter, r *http.Request) {
	ctx := r.Context()
	err1 := cache.String.SetEx(ctx, "t", "x", 100)
	err2 := cache.String.Set(ctx, "p", "x")
	expiring, err3 := cache.Generic.Ttl(ctx, "t")
	persistent, err4 := cache.Generic.Ttl(ctx, "p")
	missing, err5 := cache.Generic.Ttl(ctx, "missing-key")
	if err := errors.Join(err1, err2, err3, err4, err5); err != nil {
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{
		"expiring":   expiring >= 1 && expiring <= 100,
		"persistent": persistent,
		"missing":    missing,
	})
}

func handleRedisList(w http.ResponseWriter, r *http.Request) {
	ctx := r.Context()
	_, err := cache.List.Lpush(ctx, "l", "a", "b", "c")
	if err != nil {
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	list, err := cache.List.Lrange(ctx, "l", 0, -1).Texts()
	if err != nil {
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{"list": list})
}

func handleHash(w http.ResponseWriter, r *http.Request) {
	ctx := r.Context()
	_, err1 := cache.Hash.Hset(ctx, "h", "f1", "v1")
	_, err2 := cache.Hash.Hset(ctx, "h", "f2", "v2")
	hash, err3 := cache.Hash.Hgetall(ctx, "h").TextMap()
	if err := errors.Join(err1, err2, err3); err != nil {
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{"hash": hash})
}

func handleSet(w http.ResponseWriter, r *http.Request) {
	ctx := r.Context()
	_, err1 := cache.Set.Sadd(ctx, "st", "x", "y", "x")
	members, err2 := cache.Set.Scard(ctx, "st")
	hasX, err3 := cache.Set.Sismember(ctx, "st", "x")
	hasZ, err4 := cache.Set.Sismember(ctx, "st", "z")
	if err := errors.Join(err1, err2, err3, err4); err != nil {
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{"members": members, "has_x": hasX, "has_z": hasZ})
}

func handleSortedSet(w http.ResponseWriter, r *http.Request) {
	ctx := r.Context()
	_, err1 := cache.SortedSet.Zadd(ctx, "z", "a", 2)
	_, err2 := cache.SortedSet.Zadd(ctx, "z", "b", 1)
	_, err3 := cache.SortedSet.Zadd(ctx, "z", "c", 3)
	ranked, err4 := cache.SortedSet.Zrange(ctx, "z", 0, -1).Texts()
	score, err5 := cache.SortedSet.Zscore(ctx, "z", "a")
	if err := errors.Join(err1, err2, err3, err4, err5); err != nil {
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{"ranked": ranked, "score_of_a": int64(score)})
}

func handleTransaction(w http.ResponseWriter, r *http.Request) {
	tx := cache.Transaction()
	tx.String.Incr("tx", 1)
	tx.String.Incr("tx", 2)
	replies, err := tx.Exec(r.Context())
	if err != nil {
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	results := make([]int64, len(replies))
	for i, reply := range replies {
		if results[i], err = reply.Int64(); err != nil {
			http.Error(w, err.Error(), http.StatusInternalServerError)
			return
		}
	}
	writeJSON(w, http.StatusOK, map[string]any{"results": results})
}

// write uploads what body holds with writer, and returns the attributes of
// the object it wrote.
func write(writer *objects.Writer, body io.Reader) (*objects.ObjectAttrs, error) {
	if _, err := io.Copy(writer, body); err != nil {
		writer.Abort(err)
		return nil, err
	}
	if err := writer.Close(); err != nil {
		return nil, err
	}
	return writer.Attrs(), nil
}

// read is all of reader's content.
func read(reader *objects.Reader) ([]byte, error) {
	defer reader.Close()
	return io.ReadAll(reader)
}

// fetch makes a request to url and answers the body of its response.
func fetch(ctx context.Context, method, url string, body io.Reader) ([]byte, error) {
	req, err := http.NewRequestWithContext(ctx, method, url, body)
	if err != nil {
		return nil, err
	}
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		return nil, err
	}
	defer resp.Body.Close()
	content, err := io.ReadAll(resp.Body)
	if err != nil {
		return nil, err
	}
	if resp.StatusCode/100 != 2 {
		return nil, fmt.Errorf("%s %s: %s: %s", method, url, resp.Status, bytes.TrimSpace(content))
	}
	return content, nil
}

func writeJSON(w http.ResponseWriter, status int, v any) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	body, _ := json.Marshal(v)
	_, _ = w.Write(body)
}
