// Command configs serves the app's config: the service's own, layered from
// its files for the environment, a shared one, and the last value its change
// listener was told of.
package main

import (
	"encoding/json/v2"
	"errors"
	"log"
	"net/http"
	"os"
	"sync/atomic"

	"sdk.encore.dev/v2/config"
	"sdk.encore.dev/v2/secrets"
	"sdk.encore.dev/v2/shutdown"
)

// ApiKey is the service's secret that settings' api_key reads. A config
// never sets a secret, so it is declared here, as any secret is.
var _ = secrets.New[string]("ApiKey")

type Feature struct {
	Enabled bool `json:"enabled"`
	Level   int  `json:"level"`
}

type Settings struct {
	Greeting string          `json:"greeting"`
	MaxItems int             `json:"max_items" config:"min=1,max=500"`
	Tags     []string        `json:"tags"`
	Timeout  config.Duration `json:"timeout"`
	Feature  Feature         `json:"feature"`
	// Motto is optional, as a pointer: no file sets it.
	Motto  *string                 `json:"motto"`
	APIKey *secrets.Secret[string] `json:"api_key" config:"secret=ApiKey"`
}

type Flags struct {
	NewCheckout bool `json:"new_checkout"`
}

// settings is the service's own config, layered from its files for the
// environment.
var settings = config.New[Settings]("settings")

// flags has one value for the whole app, written beside encore.app.json.
var flags = config.New[Flags]("flags", config.Options{Scope: config.Shared})

// changedGreeting is the greeting of the last value settings' change
// listener was called with, nil until it is called.
var changedGreeting atomic.Pointer[string]

func main() {
	settings.OnChange(func(s Settings) {
		changedGreeting.Store(&s.Greeting)
	})

	mux := http.NewServeMux()
	mux.HandleFunc("GET /settings", handleSettings)
	mux.HandleFunc("GET /flags", handleFlags)
	mux.HandleFunc("GET /settings/changed", handleChanged)

	srv := &http.Server{Addr: os.Getenv("ENCORE_LISTEN_ADDR"), Handler: mux}
	shutdown.OnShutdown(srv.Shutdown)
	if err := srv.ListenAndServe(); !errors.Is(err, http.ErrServerClosed) {
		log.Fatal(err)
	}
	select {}
}

func handleSettings(w http.ResponseWriter, r *http.Request) {
	s := settings.Get()
	writeJSON(w, http.StatusOK, map[string]any{
		"greeting":        s.Greeting,
		"max_items":       s.MaxItems,
		"tags":            s.Tags,
		"timeout_seconds": int64(s.Timeout.Seconds()),
		"feature":         s.Feature,
		"motto":           s.Motto,
		"api_key":         s.APIKey.Value(),
	})
}

func handleFlags(w http.ResponseWriter, r *http.Request) {
	writeJSON(w, http.StatusOK, flags.Get())
}

func handleChanged(w http.ResponseWriter, r *http.Request) {
	writeJSON(w, http.StatusOK, map[string]any{"greeting": changedGreeting.Load()})
}

func writeJSON(w http.ResponseWriter, status int, v any) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	body, _ := json.Marshal(v)
	_, _ = w.Write(body)
}
