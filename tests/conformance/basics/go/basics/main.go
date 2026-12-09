// Command basics serves the app's API: users kept in a database, files in a
// bucket, events published to a topic and recorded by a subscription, a
// counter in a cache, and greetings from the greeter service.
package main

import (
	"context"
	"encoding/json/v2"
	"errors"
	"io"
	"log"
	"net/http"
	"net/url"
	"os"
	"time"

	"sdk.encore.dev/v2"
	"sdk.encore.dev/v2/clients"
	"sdk.encore.dev/v2/pubsub"
	"sdk.encore.dev/v2/shutdown"
	"sdk.encore.dev/v2/storage/objects"
	"sdk.encore.dev/v2/storage/postgres"
	"sdk.encore.dev/v2/storage/redis"
)

var db = postgres.NewDatabase("basics", postgres.DatabaseConfig{
	Migrations: "migrations",
})

var files = objects.NewBucket("files", objects.BucketConfig{})

var cache = redis.NewDatabase("cache", redis.DatabaseConfig{})

type Event struct {
	ID string `json:"id"`
}

var events = pubsub.NewTopic[*Event]("events", pubsub.TopicConfig{})

// record-events records each event it is handed in the database.
var _ = pubsub.NewSubscription(events, "record-events", pubsub.SubscriptionConfig[*Event]{
	Handler: func(ctx context.Context, msg pubsub.Message[*Event]) error {
		_, err := db.Exec(ctx, "INSERT INTO events (id) VALUES ($1) ON CONFLICT DO NOTHING", msg.Data.ID)
		return err
	},
})

var greeter = clients.NewServiceClient("greeter")

func main() {
	// Starts the subscription.
	encore.Start()

	mux := http.NewServeMux()
	mux.HandleFunc("POST /users/{name}", handleAddUser)
	mux.HandleFunc("GET /users/{name}", handleGetUser)
	mux.HandleFunc("PUT /files/{name}", handleUpload)
	mux.HandleFunc("GET /files/{name}", handleDownload)
	mux.HandleFunc("POST /events/{id}", handlePublish)
	mux.HandleFunc("GET /events/{id}", handleGetEvent)
	mux.HandleFunc("POST /counter", handleCount)
	mux.HandleFunc("GET /greetings/{name}", handleGreet)
	mux.HandleFunc("POST /slow/{id}", handleSlow)
	mux.HandleFunc("GET /slow/{id}", handleSlowStarted)

	srv := &http.Server{Addr: os.Getenv("ENCORE_LISTEN_ADDR"), Handler: mux}
	shutdown.OnShutdown(srv.Shutdown)
	if err := srv.ListenAndServe(); !errors.Is(err, http.ErrServerClosed) {
		log.Fatal(err)
	}
	select {}
}

func handleAddUser(w http.ResponseWriter, r *http.Request) {
	name := r.PathValue("name")
	if _, err := db.Exec(r.Context(), "INSERT INTO users (name) VALUES ($1)", name); err != nil {
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{"added": name})
}

func handleGetUser(w http.ResponseWriter, r *http.Request) {
	var name string
	err := db.QueryRow(r.Context(), "SELECT name FROM users WHERE name = $1", r.PathValue("name")).Scan(&name)
	switch {
	case errors.Is(err, postgres.ErrNoRows):
		writeJSON(w, http.StatusNotFound, map[string]any{"error": "user not found"})
	case err != nil:
		http.Error(w, err.Error(), http.StatusInternalServerError)
	default:
		writeJSON(w, http.StatusOK, map[string]any{"name": name})
	}
}

func handleUpload(w http.ResponseWriter, r *http.Request) {
	name := r.PathValue("name")
	writer := files.Upload(r.Context(), name)
	n, err := io.Copy(writer, r.Body)
	if err != nil {
		writer.Abort(err)
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	if err := writer.Close(); err != nil {
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{"name": name, "size": n})
}

func handleDownload(w http.ResponseWriter, r *http.Request) {
	reader := files.Download(r.Context(), r.PathValue("name"))
	defer reader.Close()
	// A missing object fails the first read, before anything is written.
	if n, err := io.Copy(w, reader); err != nil && n == 0 {
		http.Error(w, err.Error(), http.StatusNotFound)
	}
}

func handlePublish(w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	if _, err := events.Publish(r.Context(), &Event{ID: id}); err != nil {
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{"published": id})
}

func handleGetEvent(w http.ResponseWriter, r *http.Request) {
	var id string
	err := db.QueryRow(r.Context(), "SELECT id FROM events WHERE id = $1", r.PathValue("id")).Scan(&id)
	switch {
	case errors.Is(err, postgres.ErrNoRows):
		writeJSON(w, http.StatusNotFound, map[string]any{"error": "event not received"})
	case err != nil:
		http.Error(w, err.Error(), http.StatusInternalServerError)
	default:
		writeJSON(w, http.StatusOK, map[string]any{"received": id})
	}
}

func handleCount(w http.ResponseWriter, r *http.Request) {
	count, err := cache.String.Incr(r.Context(), "counter", 1)
	if err != nil {
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{"count": count})
}

// handleGreet answers what greeter answers.
func handleGreet(w http.ResponseWriter, r *http.Request) {
	resp, err := greeter.Get(r.Context(), "/greet/"+url.PathEscape(r.PathValue("name")))
	if err != nil {
		http.Error(w, err.Error(), http.StatusBadGateway)
		return
	}
	defer resp.Body.Close()
	w.Header().Set("Content-Type", resp.Header.Get("Content-Type"))
	w.WriteHeader(resp.StatusCode)
	_, _ = io.Copy(w, resp.Body)
}

// handleSlow holds its request until the service is asked to stop: it
// records in the cache that it began, then answers once the shutdown has
// begun, or after ten minutes, saying which.
func handleSlow(w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	if err := cache.String.Set(r.Context(), "slow:"+id, "started"); err != nil {
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	stopping := false
	select {
	case <-shutdown.Started():
		stopping = true
	case <-time.After(10 * time.Minute):
	}
	writeJSON(w, http.StatusOK, map[string]any{"slow": id, "stopping": stopping})
}

// handleSlowStarted says whether handleSlow began the request id.
func handleSlowStarted(w http.ResponseWriter, r *http.Request) {
	started := cache.String.Get(r.Context(), "slow:"+r.PathValue("id"))
	switch {
	case started.Err() != nil:
		http.Error(w, started.Err().Error(), http.StatusInternalServerError)
	case started.IsNil():
		writeJSON(w, http.StatusNotFound, map[string]any{"error": "not started"})
	default:
		writeJSON(w, http.StatusOK, map[string]any{"started": true})
	}
}

func writeJSON(w http.ResponseWriter, status int, v any) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	body, _ := json.Marshal(v)
	_, _ = w.Write(body)
}
