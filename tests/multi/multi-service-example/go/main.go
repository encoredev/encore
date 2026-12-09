// Command go-svc is the Go member of the multi-language multi-service example.
// It is one of four services (Go, Python, Rust, TypeScript) that make up a
// single Encore app; the local run orchestrator discovers all four from their
// encore.service.json files and runs each in its own process, side by side.
//
// The service uses the Go SDK (sdk.encore.dev/v2) to read a greeting from its
// own SQL database — proving that per-service runtime config and database
// provisioning work for a Go service running alongside services written in
// other languages.
package main

import (
	"errors"
	"fmt"
	"log"
	"log/slog"
	"net/http"
	"os"

	"sdk.encore.dev/v2/env"
	"sdk.encore.dev/v2/metrics"
	"sdk.encore.dev/v2/shutdown"
	"sdk.encore.dev/v2/storage/postgres"
	"sdk.encore.dev/v2/tracing"
)

// db is this service's database. Encore's static analysis discovers the
// declaration, provisions the database, and applies the migrations in
// ./migrations before the service starts. Each service in this app owns a
// distinctly-named database so the four run side by side without colliding.
var db = postgres.NewDatabase("go_db", postgres.DatabaseConfig{
	Migrations: "migrations",
})

// Greeting labels a greeting served.
type Greeting struct {
	// Seeded is whether it was read from the database, rather than the default.
	Seeded bool
}

// Greetings served, by whether they were seeded.
var greetings = metrics.NewCounterGroup[Greeting, uint64]("greetings", metrics.CounterConfig{Unit: "{greeting}"})

// Served labels a greeting served by any service.
type Served struct {
	// Source is "database" or "default".
	Source string
}

// served is the shared metric the TypeScript service declares, bound by
// name: its unit is the declaration's.
var served = metrics.NamedCounterGroup[Served, uint64]("greetings.served")

// Size of a served greeting in bytes.
var greetingSize = metrics.NewHistogram("greeting.size", metrics.HistogramConfig{Unit: "By", Scope: metrics.Shared})

func main() {
	// slog records print in the Encore log format.
	slog.SetDefault(slog.New(env.NewLogHandler(&env.LogHandlerOptions{Name: "go"})))

	mux := http.NewServeMux()
	mux.HandleFunc("GET /", handleGreeting)
	mux.HandleFunc("GET /whoami", handleWhoami)

	addr := listenAddr()
	log.Printf("go service listening on %s", addr)
	srv := &http.Server{Addr: addr, Handler: tracing.Middleware(mux)}
	// On SIGTERM, Encore closes the database once the server has drained.
	shutdown.OnShutdown(srv.Shutdown)
	if err := srv.ListenAndServe(); !errors.Is(err, http.ErrServerClosed) {
		log.Fatal(err)
	}
	// Encore exits once the shutdown completes.
	select {}
}

// handleGreeting returns the greeting seeded into this service's database,
// demonstrating that the Go service's database was provisioned and is reachable.
func handleGreeting(w http.ResponseWriter, r *http.Request) {
	ctx, span := tracing.Start(r.Context(), "load greeting")
	slog.InfoContext(ctx, "loading greeting")
	var msg string
	err := db.QueryRow(ctx,
		"SELECT message FROM greetings ORDER BY id DESC LIMIT 1").Scan(&msg)
	span.End()
	switch {
	case errors.Is(err, postgres.ErrNoRows):
		msg = "Hello from the Go service!"
	case err != nil:
		slog.ErrorContext(ctx, "query failed", "err", err)
		http.Error(w, fmt.Sprintf("query failed: %v", err), http.StatusInternalServerError)
		return
	}
	greetings.With(Greeting{Seeded: err == nil}).Increment(ctx)
	source := "default"
	if err == nil {
		source = "database"
	}
	served.With(Served{Source: source}).Increment(ctx)
	greetingSize.Record(ctx, float64(len(msg)))
	fmt.Fprintln(w, msg)
}

// handleWhoami reports which service answered, without touching infrastructure —
// a liveness probe that works as soon as the process is up.
func handleWhoami(w http.ResponseWriter, r *http.Request) {
	fmt.Fprintf(w, "service=%s lang=go\n", os.Getenv("ENCORE_SERVICE"))
}

// listenAddr mirrors the sibling fixtures: Encore's local run sets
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
