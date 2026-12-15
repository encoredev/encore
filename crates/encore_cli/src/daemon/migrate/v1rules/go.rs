//! The Go rules: an Encore v1 Go app's constructs and their v2 form on the
//! Go API framework (`framework.encore.dev/v2/api`, parser ADR 0023) and the
//! Encore Cloud SDK (`sdk.encore.dev/v2/...`).

use super::{Lang, Rule};

/// Where the exact v2 API is, for the Go rules.
pub(super) const API: &str = "\
Read the exact v2 API in the installed modules, not from memory: \
`framework.encore.dev/v2` (`api`, `errs`) and `sdk.encore.dev/v2` (`encore.Run`, \
`gateway`, `reqctx`, `storage/postgres`, `pubsub`, `cron`, `storage/objects`, \
`storage/redis`, `secrets`, `config`). `go doc <package>` shows a package's \
types; their source and README are in the module cache (`go env GOMODCACHE`).";

pub(super) const GO: &[Rule] = &[
    Rule {
        id: "minimal-change",
        lang: Lang::Go,
        title: "Change as little as possible",
        text: "Touch only what the v2 port requires. Keep file names, package names, types, \
               function names and signatures, comments and formatting as they are, as far as \
               v2 allows. Don't refactor, rename, reorder or clean up code the port doesn't \
               need to change. Keep the v1 file layout: add a file only where v2 requires one \
               (`encore.service.json`, `cmd/main/main.go`, a `<name>.config.toml`).",
    },
    Rule {
        id: "service-manifest",
        lang: Lang::Go,
        title: "A service keeps its package and gets encore.service.json and a cmd/main",
        text: "A v1 service is any package with `//encore:api` functions. In v2 it is a \
               directory with `encore.service.json` (`\"name\"`, `\"lang\": \"go\"`, \
               `\"type\": \"encore-api\"`, `\"package\": \"./cmd/main\"`). Its package keeps \
               its v1 name and files, and declares exactly one package-level \
               `var API = api.Service[*Service]{Routes: api.Routes[*Service]{...}}` with \
               `type Service struct{}` as the receiver. Its program is a separate `main` \
               package in `cmd/main/main.go` that only builds the service and serves it: \
               `if err := encore.Run(hello.API.Bind(&hello.Service{})); err != nil { log.Fatal(err) }` \
               (`encore \"sdk.encore.dev/v2\"`); what that needs from the service is exported. \
               The app root has `encore.app.json` (keep `id`) instead of `encore.app`, and \
               `go.mod` requires `sdk.encore.dev/v2` and `framework.encore.dev/v2` instead of \
               `encore.dev`. Without an auth handler, the gateway is \
               `gateway/encore.gateway.json` with `{\"name\": \"api\"}`.",
    },
    Rule {
        id: "endpoint-expose",
        lang: Lang::Go,
        title: "Endpoints are routes in the service's api.Service table",
        text: "Each `//encore:api` function becomes a method on the service type and a \
               route keyed `\"METHOD /path\"`; the handler body stays as it was. The adapter \
               follows the signature: `api.Handler` (request and response), `api.NoReq` \
               (response only), `api.NoResp` (request only) or `api.Void` (neither), as in \
               `Handle: api.Handler((*Service).World)`. v1 path parameters `:id` become \
               `{id}`, and their function arguments become fields of the request struct: \
               ``ID string `path:\"id\"` ``. `public` (and `auth`) is \
               `Expose: []string{\"api\"}` on the gateway named `api`. `private` is no \
               `Expose`, at the path v1 gave it, keyed without a method: \
               `\"/hello.Count\": {Handle: api.NoReq((*Service).Count)}`.",
    },
    Rule {
        id: "endpoint-auth-tags",
        lang: Lang::Go,
        title: "auth and tags become key-value api.Tags",
        text: "v1's `auth` access becomes the tag `\"auth\": \"required\"`, and v1 tags \
               become key-value tags on the route. The key is the tag's first word; values \
               match `[a-z0-9_-]{0,63}`, each word in kebab-case, words joined by `_`, and \
               tags with the same key are joined by `_` too: \
               `tag:cap_companies_invoice_read tag:aud_staff_user tag:aud_machine_provider` \
               becomes `Tags: api.Tags{\"auth\": \"required\", \"cap\": \"companies_invoice_read\", \
               \"aud\": \"staff-user_machine-provider\"}`. The tag classifies the endpoint; it \
               does not enforce anything (see `auth-gate`).",
    },
    Rule {
        id: "auth-gate",
        lang: Lang::Go,
        title: "Each service gates its auth-tagged endpoints itself",
        text: "v1 refused unauthenticated calls to `auth` endpoints for you. In v2 each \
               service does it explicitly in its `cmd/main`: `srv := invoices.API.Bind(...)`, \
               then `srv.UseFor(api.Tag(\"auth\", \"required\"), invoices.RequireUser)`, then \
               `encore.Run(srv)`. `RequireUser` is an `api.MiddlewareFunc(func(w \
               http.ResponseWriter, r *http.Request, next http.Handler) error {...})` in the \
               service's package: it reads the identity field from `r.Context()`, returns \
               `errs.B().Code(errs.Unauthenticated).Msg(\"not signed in\").Err()` without one, \
               and otherwise calls `next.ServeHTTP(w, r)`. Endpoints without the tag stay \
               open.",
    },
    Rule {
        id: "gateway-cors",
        lang: Lang::Go,
        title: "CORS moves from encore.app to the gateway",
        text: "v1's `global_cors` in `encore.app` becomes `cors` in \
               `gateway/encore.gateway.json`, the gateway named `api`, with the same \
               snake_case keys and values. When the gateway also authenticates \
               (`auth-handler`), the same `cors` goes in the `gateway` section of the service \
               hosting it.",
    },
    Rule {
        id: "auth-handler",
        lang: Lang::Go,
        title: "The auth handler becomes gateway middleware calling a private endpoint",
        text: "v1's `//encore:authhandler` body becomes a private endpoint of the `auth` \
               service, `\"POST /auth.Authenticate\"`, taking the token in its request \
               struct and returning the user's ID and data; `&errs.Error{Code: ...}` becomes \
               `errs.B().Code(...).Msg(...).Err()` from `framework.encore.dev/v2/errs`. The \
               gateway named `api` is hosted by a Go service named `api`: \
               `api/encore.service.json` is `{\"name\": \"api\", \"lang\": \"go\", \
               \"gateway\": {}, \"clients\": [\"auth\"]}` (no `type`, no `package`, no \
               `encore.gateway.json`), and `api/main.go` is a `main` package serving \
               `gateway.Serve(authenticate)`, where `authenticate` is a `&gateway.Middleware{Name: \
               \"authenticate\", OnRequest: func(ctx context.Context, req *gateway.Request) error \
               {...}}`. It reads the credentials (`req.Header(\"Authorization\")`), calls the \
               auth endpoint with the generated client (`authapi.Authenticate(ctx, \
               &authapi.AuthenticateInput{Body: ...})`), returns \
               `gateway.Reject(gateway.Unauthenticated, \"invalid token\")` on failure, and \
               sets the identity field with `gateway.Set(req, identity.User, ...)`. A request \
               without credentials goes through without the field, as v1 let it reach \
               endpoints without `auth`.",
    },
    Rule {
        id: "identity-field",
        lang: Lang::Go,
        title: "auth.UserID and auth.Data become a Request Context field",
        text: "v1's `auth.UserID()` and `auth.Data()` become one Request Context field \
               declared once in a shared package that is not a service (`identity/identity.go`), \
               holding a struct of the user's ID and v1's auth data with JSON tags: \
               `var User = reqctx.NewField[UserInfo](\"user\", reqctx.FieldConfig{})`: \
               not on Pub/Sub messages, as v1's subscribers got no auth data. \
               Only the gateway sets it; services read it with \
               `user, ok := identity.User.Get(ctx)`, where `ok` says whether the request has one.",
    },
    Rule {
        id: "service-client",
        lang: Lang::Go,
        title: "Calls to other services go through generated clients",
        text: "v1 called another service by importing its package (`users.Count(ctx)`). In v2 \
               the caller lists the service in `\"clients\": [\"users\"]` in its \
               `encore.service.json`, and calls the generated client \
               `<module>/<caller dir>/encore_gen/clients/<service>api`, which the daemon \
               writes: `usersapi.Count(ctx, nil)` for an endpoint without a request, \
               `&<service>api.<Endpoint>Input{...}` for one with. Convert to the caller's types \
               where the client's differ (`int(count.Users)`). Only the called service's own \
               types cross; never import its package. The called endpoint stays private.",
    },
    Rule {
        id: "raw-endpoint",
        lang: Lang::Go,
        title: "Raw endpoints use api.Raw",
        text: "`//encore:api public raw` functions become methods taking \
               `(http.ResponseWriter, *http.Request)` behind `api.Raw`. A route key \
               without a method takes every method, as v1's `method=*`. Path parameters \
               are read with `r.PathValue(\"name\")` instead of \
               `encore.CurrentRequest().PathParams.Get(\"name\")`. v2 limits request bodies to \
               2 MiB by default; a raw endpoint that reads more sets the limit v1's handler \
               allowed on its route and drops its own `http.MaxBytesReader`: \
               `{Expose: []string{\"api\"}, BodyLimit: 10 * api.MiB, Handle: api.Raw((*Service).Stripe)}`.",
    },
    Rule {
        id: "json-wire",
        lang: Lang::Go,
        title: "Public endpoints keep v1's JSON field matching",
        text: "v1 matched JSON field names case-insensitively and wrote nil slices and maps \
               as null; v2 matches names exactly and writes [] and {}. On public endpoints, \
               tag every request struct field `json:\",case:ignore\"` to keep v1's matching \
               (``Title string `json:\",case:ignore\"` ``), and note public responses with slices \
               or maps for the developer. Private endpoints take v2's defaults.",
    },
    Rule {
        id: "service-struct",
        lang: Lang::Go,
        title: "A //encore:service struct is the api.Service receiver",
        text: "v1's `//encore:service` struct and its `initService` stay, without the \
               directive: the struct is the `S` of `api.Service[*Service]`, and \
               `initService`, exported as `InitService`, builds it. `cmd/main` calls \
               `svc, err := email.InitService()`, exits with `log.Fatal(err)` on an error, and \
               passes `svc` to `email.API.Bind(svc)`. Its dependencies are built in \
               `InitService`, not discovered by Encore.",
    },
    Rule {
        id: "sqldb",
        lang: Lang::Go,
        title: "sqldb databases become postgres.NewDatabase",
        text: "`sqldb.NewDatabase(name, sqldb.DatabaseConfig{Migrations: ...})` becomes \
               `postgres.NewDatabase(name, postgres.DatabaseConfig{Migrations: ...})` \
               from `sdk.encore.dev/v2/storage/postgres`, with the same name and \
               migrations directory, so the data and migration history carry over; the \
               migration files are unchanged. `Exec`, `Query` and `QueryRow` keep their shape; \
               `sqldb.Named` becomes `postgres.Named`.",
    },
    Rule {
        id: "pubsub",
        lang: Lang::Go,
        title: "Topics and subscriptions move to sdk.encore.dev/v2/pubsub",
        text: "`pubsub.NewTopic[T]` keeps its name; `DeliveryGuarantee: pubsub.AtLeastOnce` \
               is the default (`TopicConfig{}`; `ExactlyOnce: true` for `pubsub.ExactlyOnce`), \
               and an `OrderingAttribute` makes it `pubsub.NewOrderedTopic`. `T` is the event \
               struct, not a pointer to it (`NewTopic[SignupEvent]`, `Publish(ctx, \
               SignupEvent{...})`). A subscription's handler takes `(ctx, pubsub.Message[T])` \
               and reads `msg.Data`. v2 has no infinite retries: at most 100 attempts, then the \
               dead-letter queue. Replace `RetryPolicy: &pubsub.RetryPolicy{MaxRetries: \
               pubsub.InfiniteRetries}` with `MaxAttempts: 100`, and tell the developer in the \
               port's notes.",
    },
    Rule {
        id: "cron",
        lang: Lang::Go,
        title: "Cron jobs call a path of their service",
        text: "`cron.NewJob(id, cron.JobConfig{Endpoint: Fn, ...})` becomes \
               `cron.NewJob(id, cron.JobConfig{Path: \"/digest/send\", ...})` in the service \
               that serves that path, which Encore calls with `POST`. The endpoint becomes a \
               private route at that path: `\"POST /digest/send\": {Handle: \
               api.Void((*Service).Send)}`. `Title`, `Every` and `Schedule` stay.",
    },
    Rule {
        id: "bucket",
        lang: Lang::Go,
        title: "Object storage buckets become objects.NewBucket",
        text: "`objects.NewBucket` moves from `encore.dev/storage/objects` to \
               `sdk.encore.dev/v2/storage/objects` with the same name and config; `Upload`, \
               `Abort`, `Close` and `Download` keep their shape.",
    },
    Rule {
        id: "cache-redis",
        lang: Lang::Go,
        title: "Cache clusters and keyspaces become a Redis database",
        text: "`cache.NewCluster` and its keyspaces become one \
               `redis.NewDatabase(name, redis.DatabaseConfig{})` from \
               `sdk.encore.dev/v2/storage/redis`, named as the cluster. A database without \
               `Persistent` is a cache whose entries may be evicted, which replaces the \
               cluster's `EvictionPolicy` (v2 has no policy setting). A keyspace's key pattern \
               becomes a key built in code (`requests/:key` → `\"requests/\" + p.Key`), its \
               methods become Redis commands (`Increment` becomes `DB.String.Incr(ctx, key, \
               1)`), and its `DefaultExpiry` becomes an explicit `DB.Generic.Expire(ctx, key, \
               seconds)` after each write.",
    },
    Rule {
        id: "secrets",
        lang: Lang::Go,
        title: "The secrets struct becomes secrets.New per secret",
        text: "v1's `var secrets struct { Name string }` becomes one \
               `secrets.New[string](\"Name\", secrets.Config{Scope: secrets.Shared})` \
               per field, from `sdk.encore.dev/v2/secrets`, read with `.Value()`. The secret \
               keeps its name and is shared, as v1's are, so its values carry over: a service's \
               own secret has none.",
    },
    Rule {
        id: "config",
        lang: Lang::Go,
        title: "config.Load becomes config.New with a values file",
        text: "`config.Load[*Config]()` with CUE files becomes \
               `config.New[T](\"name\")` from `sdk.encore.dev/v2/config`, read with \
               `cfg.Get().Field`, and its values move to `<name>.config.toml` beside the \
               declaration. `config.Int`, `config.String` and other `config.Value[T]` fields \
               become plain fields with JSON tags naming the TOML keys \
               (``MaxItems int `json:\"max_items\"` ``). Keep the CUE file's comments as TOML `#` \
               comments and multi-line strings as `\"\"\"` strings; a CUE \
               `if #Meta.Environment.Type == \"production\"` block becomes \
               `<name>.production.config.toml`.",
    },
];
