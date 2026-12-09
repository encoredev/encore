// Command users serves the users the gateway lets through: who a request is
// for, read from its Request Context, and what billing says of them.
package main

import (
	"encoding/json/v2"
	"errors"
	"io"
	"log"
	"log/slog"
	"net/http"
	"os"

	"gateway-app/auth"

	"sdk.encore.dev/v2/clients"
	"sdk.encore.dev/v2/env"
	"sdk.encore.dev/v2/shutdown"
	"sdk.encore.dev/v2/tracing"
)

// client calls the app's services with the trace and Request Context of the
// request each call is made for.
var client = &http.Client{
	Transport: clients.Transport(nil),
}

func main() {
	slog.SetDefault(slog.New(env.NewLogHandler(&env.LogHandlerOptions{Name: "users"})))

	mux := http.NewServeMux()
	mux.HandleFunc("GET /users/me", handleMe)
	mux.HandleFunc("GET /users/broken", handleBroken)

	srv := &http.Server{Addr: os.Getenv("ENCORE_LISTEN_ADDR"), Handler: tracing.Middleware(mux)}
	shutdown.OnShutdown(srv.Shutdown)
	if err := srv.ListenAndServe(); !errors.Is(err, http.ErrServerClosed) {
		log.Fatal(err)
	}
	select {}
}

// handleMe says whom the request is for, and what billing says of them,
// calling billing with the request's context.
func handleMe(w http.ResponseWriter, r *http.Request) {
	user, ok := auth.User.Get(r.Context())
	if !ok {
		http.Error(w, "no user in the request context", http.StatusInternalServerError)
		return
	}
	slog.InfoContext(r.Context(), "who am i", "user", user.ID)
	req, err := http.NewRequestWithContext(r.Context(), "GET", env.Service("billing").URL.JoinPath("charge").String(), nil)
	if err != nil {
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	billed, status := call(client, req)
	writeJSON(w, map[string]any{"user": user, "billing": billed, "billing_status": status})
}

// handleBroken calls billing the way that loses the request's context: with
// a client that propagates nothing, on a request made without its context.
// Billing sees no user, and the run proxy reports the call as untraced.
func handleBroken(w http.ResponseWriter, r *http.Request) {
	req, err := http.NewRequest("GET", env.Service("billing").URL.JoinPath("charge").String(), nil)
	if err != nil {
		http.Error(w, err.Error(), http.StatusInternalServerError)
		return
	}
	billed, status := call(http.DefaultClient, req)
	writeJSON(w, map[string]any{"billing": billed, "billing_status": status})
}

// call sends req with c, returning the response's body and status.
func call(c *http.Client, req *http.Request) (string, int) {
	resp, err := c.Do(req)
	if err != nil {
		return err.Error(), 0
	}
	defer resp.Body.Close()
	body, _ := io.ReadAll(resp.Body)
	return string(body), resp.StatusCode
}

func writeJSON(w http.ResponseWriter, v any) {
	w.Header().Set("Content-Type", "application/json")
	_ = json.MarshalWrite(w, v)
}
