package reqctx_test

import (
	"context"
	"fmt"
	"net/http"

	"sdk.encore.dev/v2/clients"
	"sdk.encore.dev/v2/env"
	"sdk.encore.dev/v2/reqctx"
)

// User is the user a request is made for.
type User struct {
	ID string `json:"id"`
}

// CurrentUser is the user a request is made for, set by the gateway.
var CurrentUser = reqctx.NewField[User]("current-user", reqctx.FieldConfig{})

// Tenant is the tenant a request is made for, recorded on its spans to find
// its traces by.
var Tenant = reqctx.NewField[string]("current-tenant", reqctx.FieldConfig{Trace: true})

// Read a field in a handler.
func ExampleField_Get() {
	handler := func(w http.ResponseWriter, r *http.Request) {
		user, ok := CurrentUser.Get(r.Context())
		if !ok {
			http.Error(w, "not signed in", http.StatusUnauthorized)
			return
		}
		fmt.Fprintf(w, "hello, %s", user.ID)
	}
	http.HandleFunc("GET /hello", handler)
}

// Set a field for the calls made with a context.
func ExampleField_With() {
	ctx := Tenant.With(context.Background(), "acme")
	tenant, _ := Tenant.Get(ctx)
	fmt.Println(tenant)
	// Output: acme
}

// Call another service with the Request Context of the request the call is
// made for.
//
// This example has no "Output" comment on purpose, so `go test` compiles it
// but does not run it: services are only reachable inside a running Encore
// application.
func Example_callAService() {
	client := &http.Client{Transport: clients.Transport(http.DefaultTransport)}

	invoices := func(ctx context.Context) (*http.Response, error) {
		req, err := http.NewRequestWithContext(ctx, "GET", env.Service("billing").URL.JoinPath("invoices").String(), nil)
		if err != nil {
			return nil, err
		}
		// The transport adds the fields of ctx; by hand, it would be
		// reqctx.Inject(ctx, req.Header).
		return client.Do(req)
	}
	_, _ = invoices(CurrentUser.With(context.Background(), User{ID: "u1"}))
}
