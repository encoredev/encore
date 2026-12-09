// Command hello greets by name, in words the app's shared module has.
package main

import (
	"encoding/json/v2"
	"errors"
	"log"
	"net/http"
	"os"

	"example.com/words"
	"sdk.encore.dev/v2/shutdown"
)

func main() {
	mux := http.NewServeMux()
	mux.HandleFunc("GET /hello/{name}", func(w http.ResponseWriter, r *http.Request) {
		body, _ := json.Marshal(map[string]string{"message": words.Greet(r.PathValue("name"))})
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write(body)
	})

	srv := &http.Server{Addr: os.Getenv("ENCORE_LISTEN_ADDR"), Handler: mux}
	shutdown.OnShutdown(srv.Shutdown)
	if err := srv.ListenAndServe(); !errors.Is(err, http.ErrServerClosed) {
		log.Fatal(err)
	}
	select {}
}
