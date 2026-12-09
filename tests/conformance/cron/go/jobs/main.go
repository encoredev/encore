// Command jobs serves the app's cron jobs, which Encore requests by their
// paths when they are due, and the runs they recorded in a database.
package main

import (
	"encoding/json/v2"
	"errors"
	"log"
	"net/http"
	"os"

	"sdk.encore.dev/v2/cron"
	"sdk.encore.dev/v2/shutdown"
	"sdk.encore.dev/v2/storage/postgres"
)

var db = postgres.NewDatabase("jobs", postgres.DatabaseConfig{
	Migrations: "migrations",
})

// record-run records each run, by its id, with what triggered it.
var recordRun = cron.NewJob("record-run", cron.JobConfig{
	Title: "Record a run",
	Path:  "/jobs/record",
	Every: cron.Hour,
})

// nightly does nothing: it is declared for its schedule.
var nightly = cron.NewJob("nightly", cron.JobConfig{
	Title:    "Nightly",
	Path:     "/jobs/nightly",
	Schedule: "0 3 * * *",
})

// failing fails each run.
var failing = cron.NewJob("failing", cron.JobConfig{
	Title: "Always fails",
	Path:  "/jobs/fail",
	Every: cron.Hour,
})

func main() {
	mux := http.NewServeMux()
	mux.HandleFunc("POST "+recordRun.Path, handleRecordRun)
	mux.HandleFunc("POST "+nightly.Path, handleNightly)
	mux.HandleFunc("POST "+failing.Path, handleFailing)
	mux.HandleFunc("GET /runs", handleRuns)

	srv := &http.Server{Addr: os.Getenv("ENCORE_LISTEN_ADDR"), Handler: mux}
	shutdown.OnShutdown(srv.Shutdown)
	if err := srv.ListenAndServe(); !errors.Is(err, http.ErrServerClosed) {
		log.Fatal(err)
	}
	select {}
}

func handleRecordRun(w http.ResponseWriter, r *http.Request) {
	execution := r.Header.Get(cron.IdempotencyKeyHeader)
	trigger := r.Header.Get(cron.TriggerHeader)
	// A run sent again has the same id, and is recorded once.
	if _, err := db.Exec(r.Context(), "INSERT INTO runs (execution, trigger) VALUES ($1, $2) ON CONFLICT DO NOTHING", execution, trigger); err != nil {
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{})
}

func handleNightly(w http.ResponseWriter, r *http.Request) {
	writeJSON(w, http.StatusOK, map[string]any{})
}

func handleFailing(w http.ResponseWriter, r *http.Request) {
	writeJSON(w, http.StatusInternalServerError, map[string]any{"error": "failed"})
}

func handleRuns(w http.ResponseWriter, r *http.Request) {
	runs, err := func() ([]map[string]string, error) {
		rows, err := db.Query(r.Context(), "SELECT execution, trigger FROM runs ORDER BY execution")
		if err != nil {
			return nil, err
		}
		defer rows.Close()
		runs := []map[string]string{}
		for rows.Next() {
			var execution, trigger string
			if err := rows.Scan(&execution, &trigger); err != nil {
				return nil, err
			}
			runs = append(runs, map[string]string{"execution": execution, "trigger": trigger})
		}
		return runs, rows.Err()
	}()
	if err != nil {
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{"runs": runs})
}

func writeJSON(w http.ResponseWriter, status int, v any) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	body, _ := json.Marshal(v)
	_, _ = w.Write(body)
}
