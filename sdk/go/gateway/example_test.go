package gateway_test

// These examples have no "Output" comments on purpose, so `go test` compiles
// them but does not run them: a gateway is served only inside a running
// Encore application.

import (
	"context"
	"crypto/hmac"
	"crypto/sha256"
	"encoding/base64"
	"encoding/json/v2"
	"errors"
	"log"
	"log/slog"
	"strconv"
	"strings"
	"time"

	"go.opentelemetry.io/otel/attribute"

	"sdk.encore.dev/v2/gateway"
	"sdk.encore.dev/v2/pubsub"
	"sdk.encore.dev/v2/reqctx"
	"sdk.encore.dev/v2/secrets"
	"sdk.encore.dev/v2/storage/redis"
)

// User is the user a request is made for.
type User struct {
	ID   string `json:"id"`
	Plan string `json:"plan"`
}

// CurrentUser is the user a request is made for, which the gateway sets and
// every service the request reaches reads.
var CurrentUser = reqctx.NewField[User]("current-user", reqctx.FieldConfig{})

// tokenKey signs the app's access tokens.
var tokenKey = secrets.New[string]("TokenSigningKey")

// Authenticate requests with a bearer token, an HS256 JWT signed with a
// secret: refuse those without a valid one, and say who the others are for.
func Example_authentication() {
	authenticate := &gateway.Middleware{
		Name: "authenticate",
		// The webhooks authenticate themselves.
		Match: gateway.Not(gateway.PathPrefix("/webhooks")),
		// A failure lets no one in: FailClosed is the default.
		Timeout: time.Second,
		OnRequest: func(ctx context.Context, req *gateway.Request) error {
			token, ok := strings.CutPrefix(req.Header("Authorization"), "Bearer ")
			if !ok {
				return gateway.Reject(gateway.Unauthenticated, "missing bearer token")
			}
			claims, err := verify(token, []byte(tokenKey.Value()))
			if err != nil {
				return gateway.Reject(gateway.Unauthenticated, "invalid token")
			}
			if req.Service == "admin" && claims.Role != "admin" {
				return gateway.Reject(gateway.PermissionDenied, "admins only")
			}
			user := User{ID: claims.Subject, Plan: claims.Plan}
			req.SetAttributes(attribute.String("user.id", user.ID))
			return gateway.Set(req, CurrentUser, user)
		},
	}

	if err := gateway.Serve(authenticate); err != nil {
		log.Fatal(err)
	}
}

// claims are what an access token says.
type claims struct {
	Subject string `json:"sub"`
	Role    string `json:"role"`
	Plan    string `json:"plan"`
	Expires int64  `json:"exp"`
}

// verify returns the claims of token, an HS256 JWT signed with key. A real
// app checks the header's alg too, or uses a JWT library.
func verify(token string, key []byte) (claims, error) {
	parts := strings.Split(token, ".")
	if len(parts) != 3 {
		return claims{}, errors.New("malformed token")
	}
	mac := hmac.New(sha256.New, key)
	mac.Write([]byte(parts[0] + "." + parts[1]))
	sig, err := base64.RawURLEncoding.DecodeString(parts[2])
	if err != nil || !hmac.Equal(sig, mac.Sum(nil)) {
		return claims{}, errors.New("bad signature")
	}
	payload, err := base64.RawURLEncoding.DecodeString(parts[1])
	if err != nil {
		return claims{}, err
	}
	var c claims
	if err := json.Unmarshal(payload, &c); err != nil {
		return claims{}, err
	}
	if time.Now().Unix() >= c.Expires {
		return claims{}, errors.New("expired")
	}
	return c, nil
}

// RateLimits counts the requests each client makes, for every instance of
// the gateway to share.
var RateLimits = redis.NewDatabase("rate-limits", redis.DatabaseConfig{})

// Limit the rate of requests: by client address for anonymous ones, by user
// for the others, after the Middleware that authenticates them, counting
// each in a window of a minute. A limiter whose store fails lets requests
// through.
func Example_rateLimiting() {
	const window = time.Minute

	limit := &gateway.Middleware{
		Name:    "rate-limit",
		OnError: gateway.FailOpen,
		OnRequest: func(ctx context.Context, req *gateway.Request) error {
			key, allowed := "ip:"+req.ClientIP().String(), int64(10)
			if user, ok := gateway.Get(req, CurrentUser); ok {
				key, allowed = "user:"+user.ID, 600
			}
			now := time.Now()
			start := now.Truncate(window)
			key += ":" + strconv.FormatInt(start.Unix(), 10)
			n, err := RateLimits.String.Incr(ctx, key, 1)
			if err != nil {
				return err // fails the hook, which lets the request through
			}
			if n == 1 {
				if _, err := RateLimits.Generic.Expire(ctx, key, int64(window.Seconds())); err != nil {
					return err
				}
			}
			if n > allowed {
				retry := int(start.Add(window).Sub(now).Seconds()) + 1
				return gateway.Reject(gateway.ResourceExhausted, "too many requests").
					WithHeader("Retry-After", strconv.Itoa(retry))
			}
			req.SetState(allowed - n)
			return nil
		},
		OnResponse: func(ctx context.Context, req *gateway.Request, resp *gateway.Response) {
			if remaining, ok := req.State().(int64); ok {
				resp.SetHeader("X-RateLimit-Remaining", strconv.FormatInt(remaining, 10))
			}
		},
	}

	if err := gateway.Serve(limit); err != nil {
		log.Fatal(err)
	}
}

// Usage is one request, as billing counts it.
type Usage struct {
	UserID   string
	Service  string
	Route    string
	Status   int
	Bytes    int64
	Duration time.Duration
}

// UsageEvents are the requests the gateway served, for billing.
var UsageEvents = pubsub.NewTopic[*Usage]("usage", pubsub.TopicConfig{})

// Bill each request once it is done, off its path, by publishing it to a
// topic billing subscribes to. Requests refused before they reached a
// service are free.
func Example_billing() {
	billing := &gateway.Middleware{
		Name:  "billing",
		Match: gateway.Not(gateway.Service("health")),
		OnComplete: func(ctx context.Context, done *gateway.Completed) {
			if done.RejectedBy != "" {
				return
			}
			user, ok := gateway.Get(done.Request, CurrentUser)
			if !ok {
				return
			}
			_, err := UsageEvents.Publish(ctx, &Usage{
				UserID:   user.ID,
				Service:  done.Request.Service,
				Route:    done.Request.Route,
				Status:   done.Status,
				Bytes:    done.RequestBodySize + done.ResponseBodySize,
				Duration: done.Duration,
			})
			if err != nil {
				slog.ErrorContext(ctx, "cannot bill a request", "err", err)
			}
		},
	}

	if err := gateway.Serve(billing); err != nil {
		log.Fatal(err)
	}
}

// Keep an audit log of the requests made for a tenant: those carrying its
// header, which no other request is shown to the Middleware for.
func Example_tenantAudit() {
	audit := &gateway.Middleware{
		Name:  "tenant-audit",
		Match: gateway.Header("X-Tenant-ID", gateway.Present()),
		OnComplete: func(ctx context.Context, done *gateway.Completed) {
			slog.InfoContext(ctx, "tenant request",
				"tenant", done.Request.Header("X-Tenant-ID"),
				"method", done.Request.Method,
				"path", done.Request.Path,
				"status", done.Status,
				"rejected_by", done.RejectedBy,
			)
		},
	}

	if err := gateway.Serve(audit); err != nil {
		log.Fatal(err)
	}
}
