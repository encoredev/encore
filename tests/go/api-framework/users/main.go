// Command users serves the users service: its endpoints are declared in API
// (composing admin.Routes via api.Sub), bound with API.Bind, inside middleware
// that says which service answered.
package main

import (
	"log"
	"net/http"

	encore "sdk.encore.dev/v2"
)

func main() {
	svc := newService()
	srv := API.Bind(svc)
	srv.Use(func(next http.Handler) http.Handler {
		return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			w.Header().Set("X-Served-By", "users")
			next.ServeHTTP(w, r)
		})
	})
	if err := encore.Run(srv); err != nil {
		log.Fatal(err)
	}
}
