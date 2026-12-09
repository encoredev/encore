// Package auth is what the gateway knows of the user a request is for, shared
// by the gateway and the services it reaches.
package auth

import "sdk.encore.dev/v2/reqctx"

// UserInfo is the user a request is made for.
type UserInfo struct {
	ID   string `json:"id"`
	Plan string `json:"plan"`
}

// User is the user a request is made for: the edge gateway's authenticate
// Middleware sets it, and every service the request reaches reads it, as do
// the services those call with its context.
var User = reqctx.NewField[UserInfo]("user", reqctx.FieldConfig{PubSub: true})
