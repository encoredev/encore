// Command billing charges the user a request is for, which it knows only
// from the Request Context of the calls it is sent.
package main

import (
	"errors"
	"fmt"
	"log"
	"log/slog"
	"net/http"
	"os"

	"gateway-app/auth"

	"sdk.encore.dev/v2/env"
	"sdk.encore.dev/v2/shutdown"
	"sdk.encore.dev/v2/tracing"
)

func main() {
	slog.SetDefault(slog.New(env.NewLogHandler(&env.LogHandlerOptions{Name: "billing"})))

	mux := http.NewServeMux()
	mux.HandleFunc("GET /charge", handleCharge)

	srv := &http.Server{Addr: os.Getenv("ENCORE_LISTEN_ADDR"), Handler: tracing.Middleware(mux)}
	shutdown.OnShutdown(srv.Shutdown)
	if err := srv.ListenAndServe(); !errors.Is(err, http.ErrServerClosed) {
		log.Fatal(err)
	}
	select {}
}

// handleCharge charges the user the call is made for, or refuses a call
// that names none.
func handleCharge(w http.ResponseWriter, r *http.Request) {
	user, ok := auth.User.Get(r.Context())
	if !ok {
		slog.WarnContext(r.Context(), "a charge for nobody")
		http.Error(w, "no user in the request context", http.StatusUnauthorized)
		return
	}
	slog.InfoContext(r.Context(), "charging", "user", user.ID, "plan", user.Plan)
	fmt.Fprintf(w, "charged %s on the %s plan", user.ID, user.Plan)
}
