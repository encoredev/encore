// Command hello-world is a minimal Encore Go service used as a test fixture for
// the parser and the local run orchestrator. It uses the Go SDK
// (sdk.encore.dev/v2) to talk to a SQL database and an object-storage bucket.
package main

import (
	"errors"
	"fmt"
	"io"
	"log"
	"log/slog"
	"net/http"
	"os"
	"strconv"

	"sdk.encore.dev/v2/env"
	"sdk.encore.dev/v2/metrics"
	"sdk.encore.dev/v2/shutdown"
	"sdk.encore.dev/v2/storage/objects"
	"sdk.encore.dev/v2/storage/postgres"
	"sdk.encore.dev/v2/tracing"
)

// db is the hello-world database. Encore's static analysis discovers this
// declaration, provisions the database, and applies the migrations in
// ./migrations before the service starts.
var db = postgres.NewDatabase("helloworld", postgres.DatabaseConfig{
	Migrations: "migrations",
})

// uploads is the hello-world object-storage bucket. Encore's static analysis
// discovers this declaration and provisions it — locally, via the built-in GCS
// emulator — before the service starts.
var uploads = objects.NewBucket("uploads", objects.BucketConfig{})

// Users added.
var usersAdded = metrics.NewCounter[uint64]("users_added", metrics.CounterConfig{Unit: "{user}"})

// Size of a stored upload in bytes.
var uploadSize = metrics.NewHistogram("upload.size", metrics.HistogramConfig{Unit: "By", Scope: metrics.Shared})

func main() {
	// slog records print in the Encore log format.
	slog.SetDefault(slog.New(env.NewLogHandler(&env.LogHandlerOptions{Name: "hello-world"})))

	mux := http.NewServeMux()
	mux.HandleFunc("GET /", handleHello)
	mux.HandleFunc("POST /users/{name}", handleAddUser)
	mux.HandleFunc("PUT /files/{name}", handleUpload)
	mux.HandleFunc("GET /files/{name}", handleDownload)

	addr := listenAddr()
	log.Printf("hello-world listening on %s (pid %d)", addr, os.Getpid())
	srv := &http.Server{Addr: addr, Handler: tracing.Middleware(mux)}
	// On SIGTERM, Encore closes the database once the server has drained.
	shutdown.OnShutdown(srv.Shutdown)
	if err := srv.ListenAndServe(); !errors.Is(err, http.ErrServerClosed) {
		log.Fatal(err)
	}
	// Encore exits once the shutdown completes.
	select {}
}

// handleHello greets the most recently added user — or the world if there are
// none — demonstrating a SELECT via QueryRow/Scan inside a span of its own.
func handleHello(w http.ResponseWriter, r *http.Request) {
	ctx, span := tracing.Start(r.Context(), "load user")
	var name string
	err := db.QueryRow(ctx,
		"SELECT name FROM users ORDER BY id DESC LIMIT 1").Scan(&name)
	span.End()
	switch {
	case errors.Is(err, postgres.ErrNoRows):
		name = "World"
	case err != nil:
		slog.ErrorContext(r.Context(), "query failed", "err", err)
		http.Error(w, fmt.Sprintf("query failed: %v", err), http.StatusInternalServerError)
		return
	}
	fmt.Fprintf(w, "Hello, %s!\n", name)
}

// handleAddUser inserts a user, demonstrating an INSERT via Exec.
func handleAddUser(w http.ResponseWriter, r *http.Request) {
	name := r.PathValue("name")
	slog.InfoContext(r.Context(), "adding user", "user", name)
	if _, err := db.Exec(r.Context(),
		"INSERT INTO users (name) VALUES ($1)", name); err != nil {
		slog.ErrorContext(r.Context(), "insert failed", "err", err)
		http.Error(w, fmt.Sprintf("insert failed: %v", err), http.StatusInternalServerError)
		return
	}
	usersAdded.Increment(r.Context())
	w.WriteHeader(http.StatusCreated)
	fmt.Fprintf(w, "added %s\n", name)
}

// handleUpload stores the request body as an object in the uploads bucket.
func handleUpload(w http.ResponseWriter, r *http.Request) {
	name := r.PathValue("name")
	writer := uploads.Upload(r.Context(), name)
	n, err := io.Copy(writer, r.Body)
	if err != nil {
		writer.Abort(err)
		http.Error(w, fmt.Sprintf("upload failed: %v", err), http.StatusInternalServerError)
		return
	}
	if err := writer.Close(); err != nil {
		http.Error(w, fmt.Sprintf("upload failed: %v", err), http.StatusInternalServerError)
		return
	}
	uploadSize.Record(r.Context(), float64(n))
	w.WriteHeader(http.StatusCreated)
	fmt.Fprintf(w, "stored %s\n", name)
}

// handleDownload streams an object's contents back to the client.
//
// ?offset=N (with an optional &length=N) streams only that byte range instead
// of the whole object.
func handleDownload(w http.ResponseWriter, r *http.Request) {
	name := r.PathValue("name")

	var opts []objects.DownloadOption
	if raw := r.URL.Query().Get("offset"); raw != "" {
		offset, err := strconv.ParseInt(raw, 10, 64)
		if err != nil {
			http.Error(w, fmt.Sprintf("bad offset: %v", err), http.StatusBadRequest)
			return
		}
		// A missing length means "read to the end".
		length := int64(-1)
		if raw := r.URL.Query().Get("length"); raw != "" {
			if length, err = strconv.ParseInt(raw, 10, 64); err != nil {
				http.Error(w, fmt.Sprintf("bad length: %v", err), http.StatusBadRequest)
				return
			}
		}
		opts = append(opts, objects.WithRange(offset, length))
	}

	reader := uploads.Download(r.Context(), name, opts...)
	defer reader.Close()
	if errors.Is(reader.Err(), objects.ErrInvalidArgument) {
		http.Error(w, fmt.Sprintf("bad range: %v", reader.Err()), http.StatusBadRequest)
		return
	}
	// On a missing object the first read fails before anything is written, so
	// we can still surface a 404.
	if n, err := io.Copy(w, reader); err != nil && n == 0 {
		http.Error(w, fmt.Sprintf("%s not found", name), http.StatusNotFound)
	}
}

// listenAddr mirrors the express-hello-world fixture: Encore's local run sets
// ENCORE_LISTEN_ADDR; standalone it falls back to PORT (or 8080).
func listenAddr() string {
	if addr := os.Getenv("ENCORE_LISTEN_ADDR"); addr != "" {
		return addr
	}
	if port := os.Getenv("PORT"); port != "" {
		return ":" + port
	}
	return ":8080"
}
