// Command users serves /users/*, answering with the path it was sent and the
// user the gateway's authenticate Middleware said the request is for. A plain
// net/http server.
package main

import (
	"encoding/json/v2"
	"log"
	"net/http"
	"os"
)

func main() {
	http.HandleFunc("/users/", func(w http.ResponseWriter, r *http.Request) {
		var user *string
		if vs := r.Header.Values("x-user"); len(vs) > 0 {
			user = &vs[0]
		}
		body, err := json.Marshal(map[string]any{"path": r.URL.RequestURI(), "user": user})
		if err != nil {
			http.Error(w, err.Error(), http.StatusInternalServerError)
			return
		}
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write(body)
	})

	// Encore's local run says where to listen; standalone, port 3000.
	addr := os.Getenv("ENCORE_LISTEN_ADDR")
	if addr == "" {
		addr = "127.0.0.1:3000"
	}
	log.Fatal(http.ListenAndServe(addr, nil))
}
