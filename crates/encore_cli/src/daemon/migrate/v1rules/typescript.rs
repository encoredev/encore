//! The TypeScript rules: v1's `encore.dev` to v2's `@encore.dev/framework`
//! (endpoints) and `@encore.dev/sdk` (infrastructure).

use super::{Lang, Rule};

/// Where the exact v2 API is, for the TypeScript rules.
pub(super) const API: &str = "\
Read the exact v2 API in the installed packages, not from memory: \
`node_modules/@encore.dev/framework` (`api`, `APIError`, `middleware`, `Service`) \
and `node_modules/@encore.dev/sdk` (`gateway`, `reqctx`, `clients`, \
`storage/postgres`, `pubsub`, `cron`, `storage/objects`, `storage/redis`, \
`config`): their type declarations (`.d.ts`) and README are the truth.";

pub(super) const TYPESCRIPT: &[Rule] = &[
    Rule {
        id: "minimal-change",
        lang: Lang::TypeScript,
        title: "Change as little as possible",
        text: "Touch only what the v2 port requires. Keep file names, module names, types, \
function names and signatures, comments and formatting as they are. Don't refactor, rename, \
reorder or clean up code the port doesn't need to change. Keep the v1 file layout: add a file \
only where v2 requires one (`encore.service.json`, an `index.ts` for middleware, a \
`<name>.config.json`).",
    },
    Rule {
        id: "service-manifest",
        lang: Lang::TypeScript,
        title: "Services and the app manifest",
        text: "`encore.app` becomes `encore.app.json` (keep `id`; `lang` goes). A service's \
`encore.service.ts` becomes `encore.service.json` with `\"name\"`, `\"lang\": \"typescript\"` and \
`\"type\": \"encore-api\"`, so its `api()` endpoints are read from code. When the service has \
middleware, its `index.ts` default-exports `new Service(...)` from `@encore.dev/framework`. \
Imports move from `encore.dev/api` to `@encore.dev/framework`, and from other `encore.dev/*` \
modules to `@encore.dev/sdk/*`. `package.json` depends on `@encore.dev/framework` and \
`@encore.dev/sdk` instead of `encore.dev`.",
    },
    Rule {
        id: "endpoint-expose",
        lang: Lang::TypeScript,
        title: "Exposed endpoints",
        text: "`expose: true` is refused (ENC0028): remove it from `api()`, keeping `method` and \
`path`. Every exposed path is an `api.expose` rule in the service's `encore.service.json` naming \
the gateway, with `{param}` for v1's `:param`: \
`\"api\": {\"expose\": [{\"gateway\": \"api\", \"path\": \"/users/{id}\"}]}`. An endpoint no rule \
names is private: only the app's services call it. Without an auth handler, the gateway is \
`gateway/encore.gateway.json` with `{\"name\": \"api\"}`.",
    },
    Rule {
        id: "endpoint-auth-tags",
        lang: Lang::TypeScript,
        title: "`auth: true` and tags",
        text: "`auth` on `api()` is refused. `auth: true` becomes the tag `auth: \"required\"`, \
and v1's string tags become key-value tags: `tags: { auth: \"required\", cap: \
\"companies_invoice_read\" }`. A value is `[a-z0-9_-]`, at most 63 long: each of the v1 value's \
words in kebab-case, joined by `_` (`cap:companies.invoice.read` → `cap: \
\"companies_invoice_read\"`), and several v1 tags with one key are joined by `_` too \
(`aud:staffUser`, `aud:machineProvider` → `aud: \"staff-user_machine-provider\"`). The tag \
enforces nothing by itself (see `auth-gate`).",
    },
    Rule {
        id: "auth-gate",
        lang: Lang::TypeScript,
        title: "Enforcing `auth: \"required\"`",
        text: "Nothing in v2 enforces `auth: \"required\"`. Each service with such endpoints \
installs a gate in its `index.ts`: `middleware({ target: { tags: { auth: \"required\" } } }, \
async (req, next) => ...)` from `@encore.dev/framework`, which throws \
`APIError.unauthenticated(\"not signed in\")` when `identity.get()` is `undefined` and otherwise \
returns `next(req)`, installed with `export default new Service({ middlewares: [requireAuth] })`. \
Endpoints without the tag stay open. The gateway is the one of the `auth-handler` rule.",
    },
    Rule {
        id: "gateway-cors",
        lang: Lang::TypeScript,
        title: "CORS",
        text: "v1's `global_cors` in `encore.app` is read by nothing in v2. It moves, keys and \
values unchanged (snake_case), to the gateway's `cors`: in `gateway/encore.gateway.json` for a \
gateway without code, or in the `gateway` section of the gateway service's \
`encore.service.json` when it has auth middleware (`auth-handler` rule).",
    },
    Rule {
        id: "auth-handler",
        lang: Lang::TypeScript,
        title: "The auth handler",
        text: "`authHandler` and `new Gateway(...)` go. The handler's body becomes a private \
`authenticate` endpoint of the `auth` service (`api({ method: \"POST\", path: \"/authenticate\" \
}, ...)`), taking the credentials as plain fields and returning the identity. The gateway `api` \
becomes a service hosting it: `gateway/encore.service.json` is `{\"name\": \"api\", \"lang\": \
\"typescript\", \"entry\": \"main.ts\", \"clients\": [\"auth\"], \"gateway\": {}}` (a gateway with \
code is a service, so no `encore.gateway.json`). Its `main.ts` declares a class implementing \
`gateway.Middleware` (`@encore.dev/sdk/gateway`) whose `onRequest(req)` reads \
`req.header(\"authorization\")`, returns when there is none, calls \
`auth.api.authenticate({ authorization })` (client from `./encore_gen/clients/index.js`), sets \
`req.set(identity, ...)`, and on a `CallError` with code `\"unauthenticated\"` returns \
`gateway.reject(ErrCode.Unauthenticated, \"invalid credentials\")`; it ends with \
`await gateway.serve(new Authenticate())`. A request without credentials goes through, for each \
service's gate to decide.",
    },
    Rule {
        id: "identity-field",
        lang: Lang::TypeScript,
        title: "Reading who a request is for",
        text: "`getAuthData()` from `~encore/auth` becomes the `identity` Request Context field \
(`@encore.dev/sdk/reqctx`), holding v1's auth data: declared once with \
`new Field<Identity>(\"identity\")` in the gateway service's `identity.ts`, bound in other \
services by name with `Field.named<Identity>(\"identity\")` and a copy of the same `Identity` \
type (an `identity.ts` of the service), and read with `.get()`, which is `undefined` for an \
anonymous request. Services only read it.",
    },
    Rule {
        id: "service-client",
        lang: Lang::TypeScript,
        title: "Calling other services",
        text: "`~encore/clients` goes. The calling service lists the services it calls in \
`\"clients\": [\"users\"]` in its `encore.service.json`, and Encore generates a client for each: \
`import { users } from \"./encore_gen/clients/index.js\"`, then `users.api.<endpoint>(...)`, path \
parameters as arguments, then the body or query as an object (v1's `users.get({ id })` becomes \
`users.api.get(id)`). A failed call throws `CallError` (`@encore.dev/sdk/clients`), which is not \
passed on to the caller's caller by itself.",
    },
    Rule {
        id: "raw-endpoint",
        lang: Lang::TypeScript,
        title: "Raw endpoints",
        text: "`api.raw` stays, from `@encore.dev/framework`. Its handler's parameters are \
annotated, as nothing is inferred: `(req: IncomingMessage, resp: ServerResponse)` with \
`import type { IncomingMessage, ServerResponse } from \"node:http\"`. Exposure moves to an \
`api.expose` rule as for any endpoint.",
    },
    Rule {
        id: "sqldb",
        lang: Lang::TypeScript,
        title: "SQL databases",
        text: "`SQLDatabase` from `encore.dev/storage/sqldb` becomes `Database` from \
`@encore.dev/sdk/storage/postgres`, with the same name and migrations directory so the data and \
migration history carry over: `new Database(\"orders\", { migrations: \"./migrations\" })`. \
`query`, `queryRow`, `queryAll` and `exec` keep their tagged-template form.",
    },
    Rule {
        id: "pubsub",
        lang: Lang::TypeScript,
        title: "Pub/Sub",
        text: "`Topic` and `Subscription` move from `encore.dev/pubsub` to \
`@encore.dev/sdk/pubsub`, with the same names, options and handlers.",
    },
    Rule {
        id: "cron",
        lang: Lang::TypeScript,
        title: "Cron jobs",
        text: "`CronJob` moves from `encore.dev/cron` to `@encore.dev/sdk/cron`, and \
`endpoint: <api>` becomes `path: \"<the endpoint's path>\"` on the same service. Give the \
endpoint an explicit method and path so the two agree: `api({ method: \"POST\", path: \"/purge\" \
}, ...)` and `path: \"/purge\"`. `title` and `every` or `schedule` stay.",
    },
    Rule {
        id: "bucket",
        lang: Lang::TypeScript,
        title: "Object storage",
        text: "`Bucket` moves from `encore.dev/storage/objects` to \
`@encore.dev/sdk/storage/objects`, with the same name and options.",
    },
    Rule {
        id: "cache-redis",
        lang: Lang::TypeScript,
        title: "Caches",
        text: "`CacheCluster` and its keyspaces (`encore.dev/storage/cache`) become one \
`new Database(\"<cluster name>\")` from `@encore.dev/sdk/storage/redis`; v2 has no eviction \
policy setting. Keys are strings the code builds from the old key pattern (`token/:userId` → \
`` `token/${userId}` ``), expiry is set per command in seconds (`defaultExpiry` → \
`db.string.setEx(key, value, 60 * 60)`), and each command is called on its group in the same \
expression (`(await db.string.get(key).text()) ?? undefined`).",
    },
    Rule {
        id: "secrets",
        lang: Lang::TypeScript,
        title: "Secrets",
        text: "`secret` moves from `encore.dev/config` to `@encore.dev/sdk/config` and is read \
the same way, declared shared: `secret(\"StripeKey\", { scope: \"shared\" })`. v1's secrets are \
app-wide, so a service's own secret would not get their values.",
    },
    Rule {
        id: "config",
        lang: Lang::TypeScript,
        title: "Per-environment values",
        text: "v1 has no config for TypeScript, so apps pick values in code from \
`appMeta().environment`. In v2 they are a typed `config<T>(\"name\")` from \
`@encore.dev/sdk/config`, read by calling it (`limits().maxItems`), with values in \
`<name>.config.json` beside the service's `encore.service.json` and overlays such as \
`<name>.production.config.json` for what the code picked per environment. Bounds may go in the \
type (`number & Min<1> & Max<1000>`).",
    },
];
