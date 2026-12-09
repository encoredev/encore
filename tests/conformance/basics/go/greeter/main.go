// Command greeter greets by name, with a greeting kept in a secret of its
// own. It is not exposed: only the app's other services call it.
package main

import (
	"encoding/json/v2"
	"errors"
	"log"
	"net/http"
	"os"

	"sdk.encore.dev/v2/secrets"
	"sdk.encore.dev/v2/shutdown"
)

// greeting is what greeter greets with, such as "Hello".
var greeting = secrets.New[string]("Greeting")

func main() {
	mux := http.NewServeMux()
	mux.HandleFunc("GET /greet/{name}", handleGreet)

	srv := &http.Server{Addr: os.Getenv("ENCORE_LISTEN_ADDR"), Handler: mux}
	shutdown.OnShutdown(srv.Shutdown)
	if err := srv.ListenAndServe(); !errors.Is(err, http.ErrServerClosed) {
		log.Fatal(err)
	}
	select {}
}

func handleGreet(w http.ResponseWriter, r *http.Request) {
	body, _ := json.Marshal(map[string]string{
		"greeting": greeting.Value() + ", " + r.PathValue("name") + "!",
	})
	w.Header().Set("Content-Type", "application/json")
	_, _ = w.Write(body)
}
