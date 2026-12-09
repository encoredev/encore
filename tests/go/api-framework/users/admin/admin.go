// Package admin holds the users service's admin endpoints, composed into the
// users service's API tree via api.Sub.
package admin

import (
	"context"

	"framework.encore.dev/v2/api"
)

// Admin is the users service's admin surface.
type Admin struct {
	Reset func()
}

// Routes declares the admin endpoint group mounted under /admin.
var Routes = api.Group[*Admin]{
	Expose: []string{"api"},
	Routes: api.Routes[*Admin]{
		"POST /purge": {
			Name:   "purge",
			Handle: api.NoReq((*Admin).Purge),
		},
	},
}

type Stats struct {
	Resets int `json:"resets"`
}

// Purge forgets every user.
func (a *Admin) Purge(ctx context.Context) (*Stats, error) {
	a.Reset()
	return &Stats{Resets: 1}, nil
}
