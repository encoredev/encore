// Command pubsub serves the app's API: messages published to topics, with
// attributes, retries and ordering, and recorded in a database by their
// subscriptions.
package main

import (
	"context"
	"encoding/json/v2"
	"errors"
	"fmt"
	"log"
	"net/http"
	"os"
	"time"

	"sdk.encore.dev/v2"
	"sdk.encore.dev/v2/pubsub"
	"sdk.encore.dev/v2/shutdown"
	"sdk.encore.dev/v2/storage/postgres"
)

var db = postgres.NewDatabase("pubsub", postgres.DatabaseConfig{
	Migrations: "migrations",
})

type Event struct {
	ID string `json:"id"`
}

type Number struct {
	N int `json:"n"`
}

// Order's field is OrderID in Go and order_id on the wire.
type Order struct {
	OrderID string `json:"order_id"`
}

// Note's text and tags are what a message's strings may hold beyond plain
// ASCII: see noteText and noteTags.
type Note struct {
	ID   string            `json:"id"`
	Text string            `json:"text"`
	Tags map[string]string `json:"tags"`
}

// noteText holds non-ASCII letters, a character outside the Basic
// Multilingual Plane, quotes, a backslash, a newline, a tab and a line
// separator (U+2028), each of which JSON escapes or a language may.
const noteText = "ünïcödé 中文 🎉 \"quoted\" back\\slash\nnew line\ttab\u2028end"

// noteTags' keys are the names of JavaScript's Object.prototype and two of
// its members.
var noteTags = map[string]string{"__proto__": "p", "constructor": "c", "toString": "t"}

var events = pubsub.NewTopic[*Event]("events", pubsub.TopicConfig{})

var flaky = pubsub.NewTopic[*Event]("flaky", pubsub.TopicConfig{})

var ordered = pubsub.NewOrderedTopic[*Number]("ordered", pubsub.TopicConfig{})

var chain = pubsub.NewTopic[*Event]("chain", pubsub.TopicConfig{})

var orders = pubsub.NewTopic[*Order]("orders", pubsub.TopicConfig{})

var notes = pubsub.NewTopic[*Note]("notes", pubsub.TopicConfig{})

// record-events records each event, with its attribute kind when it has one.
var _ = pubsub.NewSubscription(events, "record-events", pubsub.SubscriptionConfig[*Event]{
	Handler: func(ctx context.Context, msg pubsub.Message[*Event]) error {
		var kind *string
		if k, ok := msg.Attributes["kind"]; ok {
			kind = &k
		}
		_, err := db.Exec(ctx, "INSERT INTO events (id, kind) VALUES ($1, $2) ON CONFLICT DO NOTHING", msg.Data.ID, kind)
		return err
	},
})

// flaky-handler fails the first two deliveries of a message, and records the
// attempt that succeeds.
var _ = pubsub.NewSubscription(flaky, "flaky-handler", pubsub.SubscriptionConfig[*Event]{
	Handler: func(ctx context.Context, msg pubsub.Message[*Event]) error {
		if msg.DeliveryAttempt < 3 {
			return fmt.Errorf("failing delivery attempt %d", msg.DeliveryAttempt)
		}
		_, err := db.Exec(ctx, "INSERT INTO flaky (id, attempt) VALUES ($1, $2) ON CONFLICT DO NOTHING", msg.Data.ID, msg.DeliveryAttempt)
		return err
	},
	MinBackoff: time.Second,
	MaxBackoff: time.Second,
	MaxAttempts: 5,
})

// record-ordered records each number in the order it is delivered, failing
// the first delivery of 2 so that 3 to 5 wait for it.
var _ = pubsub.NewSubscription(ordered, "record-ordered", pubsub.SubscriptionConfig[*Number]{
	Handler: func(ctx context.Context, msg pubsub.Message[*Number]) error {
		if msg.Data.N == 2 && msg.DeliveryAttempt == 1 {
			return errors.New("failing the first delivery of 2")
		}
		_, err := db.Exec(ctx, "INSERT INTO ordered (n) VALUES ($1) ON CONFLICT DO NOTHING", msg.Data.N)
		return err
	},
	MinBackoff: time.Second,
	MaxBackoff: time.Second,
	MaxAttempts: 5,
})

// forward publishes each event on to events, as one of kind forwarded.
var _ = pubsub.NewSubscription(chain, "forward", pubsub.SubscriptionConfig[*Event]{
	Handler: func(ctx context.Context, msg pubsub.Message[*Event]) error {
		_, err := events.Publish(ctx, &Event{ID: msg.Data.ID + "-forwarded"}, pubsub.Attributes{"kind": "forwarded"})
		return err
	},
})

// record-orders records each order by its ID, which only a message decoded
// by the field's wire name has.
var _ = pubsub.NewSubscription(orders, "record-orders", pubsub.SubscriptionConfig[*Order]{
	Handler: func(ctx context.Context, msg pubsub.Message[*Order]) error {
		_, err := db.Exec(ctx, "INSERT INTO orders (id) VALUES ($1) ON CONFLICT DO NOTHING", msg.Data.OrderID)
		return err
	},
})

// record-notes records each note as it was delivered.
var _ = pubsub.NewSubscription(notes, "record-notes", pubsub.SubscriptionConfig[*Note]{
	Handler: func(ctx context.Context, msg pubsub.Message[*Note]) error {
		tags, err := json.Marshal(msg.Data.Tags)
		if err != nil {
			return err
		}
		_, err = db.Exec(ctx, "INSERT INTO notes (id, text, tags) VALUES ($1, $2, $3::text::jsonb) ON CONFLICT DO NOTHING", msg.Data.ID, msg.Data.Text, string(tags))
		return err
	},
})

func main() {
	// Starts the subscriptions.
	encore.Start()

	mux := http.NewServeMux()
	mux.HandleFunc("POST /events/{id}", handlePublishEvent)
	mux.HandleFunc("GET /events/{id}", handleGetEvent)
	mux.HandleFunc("POST /flaky/{id}", handlePublishFlaky)
	mux.HandleFunc("GET /flaky/{id}", handleGetFlaky)
	mux.HandleFunc("POST /ordered", handlePublishOrdered)
	mux.HandleFunc("GET /ordered", handleGetOrdered)
	mux.HandleFunc("POST /chain/{id}", handlePublishChain)
	mux.HandleFunc("POST /orders/{id}", handlePublishOrder)
	mux.HandleFunc("GET /orders/{id}", handleGetOrder)
	mux.HandleFunc("POST /notes/{id}", handlePublishNote)
	mux.HandleFunc("GET /notes/{id}", handleGetNote)

	srv := &http.Server{Addr: os.Getenv("ENCORE_LISTEN_ADDR"), Handler: mux}
	shutdown.OnShutdown(srv.Shutdown)
	if err := srv.ListenAndServe(); !errors.Is(err, http.ErrServerClosed) {
		log.Fatal(err)
	}
	select {}
}

func handlePublishEvent(w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	var opts []pubsub.PublishOption
	if r.URL.Query().Has("kind") {
		opts = append(opts, pubsub.Attributes{"kind": r.URL.Query().Get("kind")})
	}
	msgID, err := events.Publish(r.Context(), &Event{ID: id}, opts...)
	if err != nil {
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{"published": id, "has_message_id": msgID != ""})
}

func handleGetEvent(w http.ResponseWriter, r *http.Request) {
	var id string
	var kind *string
	err := db.QueryRow(r.Context(), "SELECT id, kind FROM events WHERE id = $1", r.PathValue("id")).Scan(&id, &kind)
	switch {
	case errors.Is(err, postgres.ErrNoRows):
		writeJSON(w, http.StatusNotFound, map[string]any{"error": "not received"})
	case err != nil:
		http.Error(w, err.Error(), http.StatusInternalServerError)
	default:
		writeJSON(w, http.StatusOK, map[string]any{"id": id, "kind": kind})
	}
}

func handlePublishFlaky(w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	if _, err := flaky.Publish(r.Context(), &Event{ID: id}); err != nil {
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{"published": id})
}

func handleGetFlaky(w http.ResponseWriter, r *http.Request) {
	var id string
	var attempt int
	err := db.QueryRow(r.Context(), "SELECT id, attempt FROM flaky WHERE id = $1", r.PathValue("id")).Scan(&id, &attempt)
	switch {
	case errors.Is(err, postgres.ErrNoRows):
		writeJSON(w, http.StatusNotFound, map[string]any{"error": "not received"})
	case err != nil:
		http.Error(w, err.Error(), http.StatusInternalServerError)
	default:
		writeJSON(w, http.StatusOK, map[string]any{"id": id, "attempt": attempt})
	}
}

func handlePublishOrdered(w http.ResponseWriter, r *http.Request) {
	for n := 1; n <= 5; n++ {
		if _, err := ordered.Publish(r.Context(), &Number{N: n}, "k"); err != nil {
			http.Error(w, err.Error(), http.StatusInternalServerError)
			return
		}
	}
	writeJSON(w, http.StatusOK, map[string]any{"published": 5})
}

func handleGetOrdered(w http.ResponseWriter, r *http.Request) {
	order, err := func() ([]int, error) {
		rows, err := db.Query(r.Context(), "SELECT n FROM ordered ORDER BY seq")
		if err != nil {
			return nil, err
		}
		defer rows.Close()
		order := []int{}
		for rows.Next() {
			var n int
			if err := rows.Scan(&n); err != nil {
				return nil, err
			}
			order = append(order, n)
		}
		return order, rows.Err()
	}()
	switch {
	case err != nil:
		http.Error(w, err.Error(), http.StatusInternalServerError)
	case len(order) < 5:
		writeJSON(w, http.StatusNotFound, map[string]any{"error": "not received"})
	default:
		writeJSON(w, http.StatusOK, map[string]any{"order": order})
	}
}

func handlePublishChain(w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	if _, err := chain.Publish(r.Context(), &Event{ID: id}); err != nil {
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{"published": id})
}

func handlePublishOrder(w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	if _, err := orders.Publish(r.Context(), &Order{OrderID: id}); err != nil {
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{"published": id})
}

func handleGetOrder(w http.ResponseWriter, r *http.Request) {
	var id string
	err := db.QueryRow(r.Context(), "SELECT id FROM orders WHERE id = $1", r.PathValue("id")).Scan(&id)
	switch {
	case errors.Is(err, postgres.ErrNoRows):
		writeJSON(w, http.StatusNotFound, map[string]any{"error": "not received"})
	case err != nil:
		http.Error(w, err.Error(), http.StatusInternalServerError)
	default:
		writeJSON(w, http.StatusOK, map[string]any{"order_id": id})
	}
}

func handlePublishNote(w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	if _, err := notes.Publish(r.Context(), &Note{ID: id, Text: noteText, Tags: noteTags}); err != nil {
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{"published": id})
}

func handleGetNote(w http.ResponseWriter, r *http.Request) {
	var id, text, tags string
	err := db.QueryRow(r.Context(), "SELECT id, text, tags::text FROM notes WHERE id = $1", r.PathValue("id")).Scan(&id, &text, &tags)
	switch {
	case errors.Is(err, postgres.ErrNoRows):
		writeJSON(w, http.StatusNotFound, map[string]any{"error": "not received"})
	case err != nil:
		http.Error(w, err.Error(), http.StatusInternalServerError)
	default:
		var decoded map[string]string
		if err := json.Unmarshal([]byte(tags), &decoded); err != nil {
			http.Error(w, err.Error(), http.StatusInternalServerError)
			return
		}
		writeJSON(w, http.StatusOK, map[string]any{"id": id, "text": text, "tags": decoded})
	}
}

func writeJSON(w http.ResponseWriter, status int, v any) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	body, _ := json.Marshal(v)
	_, _ = w.Write(body)
}
