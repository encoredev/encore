#!/usr/bin/env bash
# End-to-end check of the container runtime. `encore build docker` builds the
# fixture app's three services into two images: `core`, where users and
# accounts share a container, assembled without a daemon from custom builds,
# and `billing`, a Go service that sets no build or base image, built in a
# container by buildx onto the default distroless base. Each starts from the
# infra config `encore build infracfg` wrote for its image, with calls
# between containers signed, and a Postgres the users service reaches through
# its container's infra proxy.
#
# It checks public routing; calls between containers both ways, and between
# the services that share one; that forged calls get a generic 401, and the
# edge logs why; that a service's slice of the runtime config points it at
# its container's egress endpoint and infra proxy, and holds no secret; that
# only the supervisor, which serves the container's edge, holds the signing
# key, and only the supervisor and the infra proxy the database password, and
# that a service's user cannot read them; that every image runs the infra
# proxy, since the app declares a database; and that the proxy comes with its
# license and notice.
#
# Then it restarts both containers with their infra configs' `tracing` and
# `logs` sending spans (OTLP/gRPC) and log records (OTLP/HTTP) to an
# OpenTelemetry Collector, which writes what it receives to a file. It checks
# that a service's slice names the collector as its traces destination, its
# header a reference to an environment variable, whose value every span arrives
# with;
# what the log collector prints and sends: the services' lines in the Encore
# log format, plain lines wrapped, and the supervisor's own, each under its
# service, and a request's line in its trace; the gateway's spans: a public
# request's edge span as its trace's root, under the gateway's resource, a
# call's span under the service called, once for a call within a container,
# a client's trace continued, and a refused call under the edge's own; that a container stopped right after a
# request still sends its span and lines; and that at head ratio 0 no trace
# is sent, though services still get its context.
#
# Needs podman or docker, Go, jq, protoc, the OpenTelemetry Collector contrib
# image (OTELCOL_IMAGE overrides it), and an encore CLI with the image
# binaries built (`cargo xtask build-image-bins`). Usage, from anywhere:
#
#   ENCORE=target/debug/encore tests/containers/run.sh
#
# ENCORE defaults to `encore` on PATH. ENGINE defaults to the engine the CLI
# loads images into: docker if it is on PATH, else podman.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
encore=${ENCORE:-encore}
if [[ $encore == */* ]]; then
  encore=$(cd "$(dirname "$encore")" && pwd)/$(basename "$encore")
fi
engine=${ENGINE:-$(command -v docker || command -v podman || true)}
if [[ -z $engine ]]; then
  echo "run.sh: needs podman or docker (or set ENGINE)" >&2
  exit 2
fi
for tool in jq protoc go; do
  if ! command -v "$tool" >/dev/null; then
    echo "run.sh: needs $tool" >&2
    exit 2
  fi
done

otelcol_image=${OTELCOL_IMAGE:-docker.io/otel/opentelemetry-collector-contrib:0.137.0}

run_id=e2e-$$-$RANDOM
work=$(mktemp -d)
network=encore-$run_id
images=(core billing)
failures=0

cleanup() {
  for name in "${images[@]}" postgres otelcol; do
    "$engine" rm -f -v "$run_id-$name" >/dev/null 2>&1 || true
  done
  "$engine" network rm "$network" >/dev/null 2>&1 || true
  for name in "${images[@]}"; do "$engine" rmi "localhost/$run_id-$name:e2e" >/dev/null 2>&1 || true; done
  rm -rf "$work"
}
trap cleanup EXIT

pass() { echo "ok    $1"; }
fail() {
  echo "FAIL  $1"
  echo "      want: $3"
  echo "      got:  ${2//$'\n'/$'\n'            }"
  failures=$((failures + 1))
}
# check <what> <got> <want>: got contains want.
check() { if [[ $2 == *"$3"* ]]; then pass "$1"; else fail "$@"; fi; }
# check_eq <what> <got> <want>: got is exactly want.
check_eq() { if [[ $2 == "$3" ]]; then pass "$1"; else fail "$@"; fi; }
# check_soon <what> <want> <command...>: the command prints exactly want
# within a few seconds. For what the containers log, which follows what they
# do.
check_soon() {
  local what=$1 want=$2 got
  shift 2
  for _ in $(seq 30); do
    got=$("$@")
    [[ $got == "$want" ]] && break
    sleep 0.1
  done
  check_eq "$what" "$got" "$want"
}

echo "==> building the images"
(cd "$here/app" && "$encore" build docker --tag "localhost/$run_id-{name}:e2e" \
  --metadata-out "$work/metadata" --ui plain) >"$work/build.log" 2>&1 || {
  cat "$work/build.log" >&2
  exit 1
}

echo "==> generating the infra configs"
"$encore" build infracfg "$work/metadata" -o "$work/infra.{image}.json"
for image in "${images[@]}"; do
  if [[ ! -f $work/infra.$image.json ]]; then
    echo "run.sh: $encore wrote no infra config for $image; it predates one config per image" >&2
    exit 1
  fi
done
# An encore older than signing writes `noop`, and the checks below would then
# pass or fail for the wrong reasons.
if ! grep -q '"type": "key"' "$work/infra.core.json"; then
  echo "run.sh: $encore generated an infra config that does not sign calls:" >&2
  cat "$work/infra.core.json" >&2
  exit 1
fi

"$engine" network create "$network" >/dev/null
key=$(head -c 32 /dev/urandom | base64)
db_password=$(head -c 16 /dev/urandom | base64 | tr -d '/+=')

echo "==> starting postgres"
"$engine" run -d --name "$run_id-postgres" --network "$network" --network-alias postgres \
  -e POSTGRES_PASSWORD="$db_password" -e POSTGRES_DB=e2e \
  docker.io/encoredotdev/postgres:18 >/dev/null
# Over TCP: the image's init runs a temporary server on the Unix socket only.
ready=
for _ in $(seq 100); do
  if "$engine" exec "$run_id-postgres" pg_isready -q -h 127.0.0.1 -U postgres -d e2e; then
    ready=1
    break
  fi
  sleep 0.2
done
if [[ -z $ready ]]; then
  echo "run.sh: postgres did not become ready" >&2
  "$engine" logs "$run_id-postgres" >&2
  exit 1
fi
# The generator has no databases to describe; a deployer adds its own.
for image in "${images[@]}"; do
  # Exercise a base-image default in a field that maps an unrecognized
  # value to "unspecified". Keep the signing identity the same across images.
  jq '.metadata.cloud = "${PATH:-unknown}" | .sql_servers = [{
    host: "${DB_HOST:-postgres}:${DB_PORT:-5432}",
    tls_config: {disabled: true},
    databases: {users: {
      name: "${DB_NAME:-other}", username: "${DB_USERNAME}",
      max_connections: {"$env":"DB_POOL","default":17}, password: "${DB_PASSWORD}"
    }}
  }]' "$work/infra.$image.json" >"$work/infra.sql.json"
  mv "$work/infra.sql.json" "$work/infra.$image.json"
  chmod 644 "$work/infra.$image.json"
done

# Validate both files before building, with no deploy-time credentials. A
# bad config for one image must stop even a build of several images.
echo "==> checking and embedding the infra configs"
(cd "$here/app" && "$encore" build check --config "$work/infra.{image}.json" --json) >"$work/check.json" || {
  cat "$work/check.json" >&2
  exit 1
}
check_eq "build check reports the password reference" \
  "$(jq -r '.infra_variables.core.DB_PASSWORD' "$work/check.json")" secret
check_eq "build check reports file defaults without consulting the build environment" \
  "$(jq -r '.infra_defaults.core | [.DB_HOST, .DB_PORT, .DB_POOL] | join(":")' "$work/check.json")" postgres:5432:17
check_eq "build check names the validated config for each image" \
  "$(jq -r '.infra_configs.core' "$work/check.json")" "$work/infra.core.json"
# Each finding must identify the file, including across images.
for image in "${images[@]}"; do
  jq '.sql_servers[0].databases.users.max_connections = "ten" | .typo = true' \
    "$work/infra.$image.json" >"$work/bad.$image.json"
done
if (cd "$here/app" && "$encore" build check --config "$work/bad.{image}.json" --json) >"$work/errors.json"; then
  echo "run.sh: build check accepted invalid configs" >&2
  exit 1
fi
check_eq "two independent problems per image count as four findings" \
  "$(jq -r '[.errors, (.findings | length)] | @csv' "$work/errors.json")" "4,4"
for image in "${images[@]}"; do
  check_eq "each $image finding names the file and image" \
    "$(jq --arg prefix "infra config $work/bad.$image.json for image \"$image\"" \
      '[.findings[].message | select(startswith($prefix))] | length' "$work/errors.json")" 2
done
check "the wrong type identifies the nested field beside references" \
  "$(jq -r '.findings[].message' "$work/errors.json")" \
  '`sql_servers[0].databases.users.max_connections`: expected an integer, found a string'
# One invalid file prevents delivery of *either* image.
cp "$work/infra.core.json" "$work/bad.core.json"
jq '.sql_servers[0].databases.users.max_connections = -1' \
  "$work/infra.billing.json" >"$work/bad.billing.json"
if (cd "$here/app" && "$encore" build docker --tag "localhost/$run_id-{name}:e2e" \
    --config "$work/bad.{image}.json" --ui plain) >"$work/bad.log" 2>&1; then
  echo "run.sh: image build accepted a negative pool size" >&2
  exit 1
fi
check "invalid config identifies the database field before delivery" \
  "$(cat "$work/bad.log")" "sql_servers[0].databases.users.max_connections"
# Values accidentally present in the build environment must never be expanded.
(cd "$here/app" && DB_USERNAME=build_only DB_PASSWORD=build_only DB_POOL=invalid \
  "$encore" build docker --tag "localhost/$run_id-{name}:e2e" \
  --config "$work/infra.{image}.json" --ui plain) >"$work/build.log" 2>&1 || {
  cat "$work/build.log" >&2
  exit 1
}
for image in "${images[@]}"; do
  check "the build confirms embedding the $image config" "$(cat "$work/build.log")" \
    "Validated and embedded infra config $work/infra.$image.json in image \"$image\""
done
check "the image still needs the username at runtime" "$(tr -s ' ' <"$work/build.log")" \
  "DB_USERNAME string required at runtime"
check "the build reports the configured pool size" "$(tr -s ' ' <"$work/build.log")" \
  "DB_POOL integer default: 17"
check "the image supplies PATH" "$(tr -s ' ' <"$work/build.log")" \
  "PATH string image default"

# These fail before the supervisor starts any service. Its own log message
# must identify the missing or invalid input without echoing its value.
if log=$("$engine" run --rm -e DB_POOL=17 "localhost/$run_id-core:e2e" 2>&1); then
  echo "run.sh: container accepted a missing username" >&2
  exit 1
fi
check "startup names the missing username" "$log" \
  "sql_servers[0].databases.users.username: environment variable DB_USERNAME is not set"
if log=$("$engine" run --rm -e DB_USERNAME=postgres -e DB_POOL=private-value "localhost/$run_id-core:e2e" 2>&1); then
  echo "run.sh: container accepted an invalid pool size" >&2
  exit 1
fi
check "startup identifies the invalid integer" "$log" \
  "sql_servers[0].databases.users.max_connections: environment variable DB_POOL must contain an integer"
check_eq "startup keeps the supplied value out of logs" "$(grep -c private-value <<<"$log" || true)" 0

# The query below needs the host fallback (empty), port fallback (absent)
# and database name override. Later the telemetry checks mount a config.
config=(-e DB_USERNAME=postgres -e DB_HOST= -e DB_NAME=e2e)

# start <image> [KEY=value...]: runs the image with $config, returning its
# host port once its gateway is healthy, and failing with its logs if it never
# is. Called in a subshell, so it records nothing; cleanup knows the names.
start() {
  local image=$1 name="$run_id-$1"
  shift
  local env=()
  for var in "$@"; do env+=(-e "$var"); done
  "$engine" rm -f -v "$name" >/dev/null 2>&1 || true
  "$engine" run -d --name "$name" --network "$network" --network-alias "$image" \
    -p 127.0.0.1::8080 "${config[@]//@image@/$image}" "${env[@]}" "localhost/$run_id-$image:e2e" >/dev/null
  local port
  port=$("$engine" port "$name" 8080/tcp 2>/dev/null | head -1 | sed 's/.*://') || true
  for _ in $(seq 300); do
    [[ -n $port ]] || break
    if curl -sf -o /dev/null "http://127.0.0.1:$port/__encore/healthz"; then
      echo "$port"
      return
    fi
    sleep 0.1
  done
  echo "run.sh: $image never became healthy:" >&2
  "$engine" logs "$name" >&2
  exit 1
}

echo "==> starting core and billing, signing with one key"
# Every container is handed the same secrets: billing's infra proxy needs the
# password as much as core's.
secrets=("ENCORE_SERVICE_AUTH_KEY=$key" "DB_PASSWORD=$db_password")
core=$(start core "${secrets[@]}")
billing=$(start billing "${secrets[@]}")
C=http://127.0.0.1:$core
B=http://127.0.0.1:$billing

# environs <container>: every Encore process's environment, one
# "<command> <NAME>=<value>" line per variable. Read with privilege: the
# supervisor and the infra proxy are not dumpable, which closes
# their environments even to processes of their own user.
environs() {
  # shellcheck disable=SC2016 # expanded by the container's shell
  "$engine" exec --privileged "$1" sh -c '
    for p in /proc/[0-9]*; do
      cmd=$(cat "$p/cmdline" 2>/dev/null | tr "\0" " " | cut -d" " -f1)
      case "$cmd" in /encore/*|/app/*)
        cat "$p/environ" | tr "\0" "\n" | sed "s|^|$cmd |";;
      esac
    done'
}
core_env=$(environs "$run_id-core")

# env_of <command> <NAME>: a variable of one of core's Encore processes.
env_of() {
  local line
  while IFS= read -r line; do
    if [[ $line == "$1 $2="* ]]; then
      echo "${line#"$1 $2="}"
      return
    fi
  done <<<"$core_env"
}

# holders <secret>: the Encore processes in core whose environment holds the
# secret, under any name.
holders() { grep -F -- "$1" <<<"$core_env" | cut -d" " -f1 | sort -u | tr "\n" " "; }

# decoded: the ENCORE_RUNTIME_CONFIG value on stdin, as the encoded proto.
decoded() {
  local value
  value=$(cat)
  if [[ $value == gzip:* ]]; then
    base64 -d <<<"${value#gzip:}" | gzip -dc
  else
    base64 -d <<<"$value"
  fi
}

# as_text: the encoded runtime config on stdin, one "<path>.<field>: <value>"
# line per field and "<path> {}" per empty message, in the proto's order.
as_text() {
  protoc --decode=encore.runtime.v1.RuntimeConfig -I "$repo/proto" \
    "$repo/proto/encore/runtime/v1/runtime.proto" | awk '
      / \{$/ { open[++depth] = $1; empty[depth] = 1; empty[depth - 1] = 0; next }
      /^ *\}$/ { if (empty[depth]) print prefix() " {}"; depth--; next }
      { empty[depth] = 0; sub(/^ +/, ""); print (depth ? prefix() "." : "") $0 }
      function prefix(  p, i) { p = open[1]; for (i = 2; i <= depth; i++) p = p "." open[i]; return p }'
}

# logged <container> <jq condition>: the gateway's request log lines that meet
# the condition, as "<listener> <status> <path> <error>". A line is written
# once its response is, so this waits a little for one.
logged() {
  local format='"\(.listener) \(.status) \(.path)" + (if .error then " " + .error else "" end)'
  local lines
  for _ in $(seq 30); do
    lines=$("$engine" logs "$1" 2>&1 |
      jq -Rr "fromjson? | select(.message == \"request completed\") | select($2) | $format" |
      sort -u)
    [[ -n $lines ]] && break
    sleep 0.1
  done
  echo "$lines"
}

# ready <container>: the processes its supervisor saw become ready.
ready() {
  "$engine" logs "$1" 2>&1 | jq -Rr 'fromjson? | select(.message == "ready") | .unit' |
    sort -u | tr "\n" " "
}

# encore_headers: the x-encore-* headers in a service's echo on stdin.
encore_headers() { grep -o 'x-encore-[a-z-]*=[^ ]*' | tr "\n" " "; }

echo "==> checks"
for image in "${images[@]}"; do
  "$engine" cp "$run_id-$image:/encore/infra.config.json" "$work/embedded.$image.json"
  check_eq "$image contains the config verbatim" \
    "$(cmp -s "$work/infra.$image.json" "$work/embedded.$image.json" && echo identical)" identical
done
check "the build assembles core, of two services, without a daemon" \
  "$(grep -o 'holds several services.*' "$work/build.log" | head -1)" "using daemonless assembly"
check "and builds billing, a Go service on the defaults, in a container by buildx" \
  "$(grep -o "building localhost/$run_id-billing:e2e with [a-z]* buildx" "$work/build.log" | head -1)" \
  "buildx"
check_soon "core runs its services and the infra proxy, the supervisor serving its edge" \
  "accounts infra-proxy users " ready "$run_id-core"
check_soon "billing runs the infra proxy too: no service uses a database, but the app declares one" \
  "billing infra-proxy " ready "$run_id-billing"

check "a public request reaches a local service" "$(curl -s "$C/users/hello")" "users on"
check "and the other in its container" "$(curl -s "$C/accounts/hello")" "accounts on"
check "a public request for the other container is relayed, signed" \
  "$(curl -s "$C/billing/hello")" "billing on"
check "users calls billing across containers" \
  "$(curl -s "$C/users/call/billing")" "called billing: 200"
check "billing calls users across containers" \
  "$(curl -s "$B/billing/call/users")" "called users: 200"
check_eq "a verified call reaches the service as noop, without its signature" \
  "$(curl -s "$C/users/call/billing" | sed -n 2p | encore_headers)" "x-encore-meta-svc-auth-method=noop "

users_addr=$(env_of /app/users/users ENCORE_LISTEN_ADDR)
accounts_addr=$(env_of /app/accounts/accounts ENCORE_LISTEN_ADDR)
if [[ $users_addr == 127.0.0.1:* && $accounts_addr == 127.0.0.1:* && $users_addr != "$accounts_addr" ]]; then
  pass "users and accounts listen on loopback ports of their own"
else
  fail "users and accounts listen on loopback ports of their own" \
    "users on ${users_addr:-nothing}, accounts on ${accounts_addr:-nothing}" "two loopback addresses"
fi
check "users calls accounts in its own container" \
  "$(curl -s "$C/users/call/accounts")" "called accounts: 200"
reply=$(curl -s "$C/users/call/accounts" | sed -n 2p)
read -r method path host _ <<<"${reply#*: }"
check_eq "which receives it on its own port, as the SDK marks a call" \
  "$method $path $host $(encore_headers <<<"$reply")" \
  "GET /accounts/hello host=$accounts_addr x-encore-meta-svc-auth-method=noop "
check_eq "and the gateway delivers it from the egress endpoint, never leaving the container" \
  "$(logged "$run_id-core" '.service == "accounts" and .kind == "internal"')" \
  "egress 200 /accounts/accounts/hello"

echo "==> the services' runtime config"
egress=$("$engine" logs "$run_id-core" 2>&1 |
  jq -Rr 'fromjson? | select(.message == "serving the edge") | .egress' | head -1)
sql=$(env_of /encore/bin/infra-proxy ENCORE_LISTEN_ADDR)
users_cfg=$(curl -s "$C/users/config")
check_eq "users shows the runtime config the supervisor started it with" \
  "$users_cfg" "$(env_of /app/users/users ENCORE_RUNTIME_CONFIG)"
users_slice=$(decoded <<<"$users_cfg" | as_text)
check "the missing pool variable uses its typed config default" "$users_slice" \
  'infra.resources.sql_clusters.databases.conn_pools.max_connections: 17'
check_eq "its databases are on the infra proxy, at the address the supervisor gave it" \
  "$(grep '^infra.resources.sql_clusters.servers.host: ' <<<"$users_slice")" \
  "infra.resources.sql_clusters.servers.host: \"$sql\""
check_eq "as a placeholder role, not the database's" \
  "$(grep '^infra.credentials.sql_roles\.' <<<"$users_slice" | grep -v '\.rid: ' | tr "\n" " ")" \
  'infra.credentials.sql_roles.username: "encore" infra.credentials.sql_roles.password.embedded: "encore" '
check_eq "it reaches every service through the egress endpoint" \
  "$(grep '^deployment.service_discovery.services.value.base_url: ' <<<"$users_slice" |
    sed 's/.*: //' | sort | tr "\n" " ")" \
  "\"http://$egress/accounts\" \"http://$egress/billing\" \"http://$egress/users\" "
check_eq "and holds no signing keys: its calls are noop, and the gateway signs them" \
  "$(grep 'encore_auth\|^deployment.auth_methods' <<<"$users_slice" | tr "\n" " ")" \
  "deployment.auth_methods.noop {} "
for svc in users accounts billing; do
  base=$C
  [[ $svc == billing ]] && base=$B
  slice=$(curl -s "$base/$svc/config" | decoded | as_text)
  check_eq "the $svc service's runtime config is its own, and holds neither the key nor the database password" \
    "$(grep '^deployment.hosted_services.name: ' <<<"$slice"), $(grep -cF -e "$key" -e "$db_password" <<<"$slice") secrets" \
    "deployment.hosted_services.name: \"$svc\", 0 secrets"
done
check "a service queries its database through the infra proxy, as the database's role" \
  "$(curl -s "$C/users/sql")" "queried as postgres e2e"

echo "==> forged calls"
app_slug=$(sed -n 's/^environment\.app_slug: "\(.*\)"$/\1/p' <<<"$users_slice")
env_name=$(sed -n 's/^environment\.env_name: "\(.*\)"$/\1/p' <<<"$users_slice")
read -r day stamp < <(LC_ALL=C date -u '+%Y%m%d %a, %d %b %Y %H:%M:%S GMT')
zeros=$(printf '%064d' 0)
# forge <id> [curl args...]: calls billing's secret endpoint as another
# container would, tagged with a correlation id the gateway logs, and prints
# the status. The body is kept in $work/forged-<id>.
forge() {
  curl -s -o "$work/forged-$1" -w '%{http_code}' -H "x-correlation-id: e2e-$1" \
    -H 'x-encore-service: billing' "${@:2}" "$B/billing/secret"
}
# signed <id> <env name>: forge, signed for the environment env name of this
# app with key 1, but with a made-up signature.
signed() {
  forge "$1" -H 'x-encore-meta-svc-auth-method: encore-auth' -H "x-encore-meta-date: $stamp" \
    -H "x-encore-meta-svc-auth: ENCORE1-HMAC-SHA3-256 cred=\"$day/$app_slug/$2/1\", op=$zeros, sig=$zeros"
}
# refusal <id>: what billing's gateway logged of the forged call.
refusal() { logged "$run_id-billing" ".correlation_id == \"e2e-$1\""; }

check_eq "an unsigned call naming a service gets a 401" \
  "$(forge unsigned -H 'x-encore-meta-caller: api:admin.Purge')" 401
check "and the gateway logs that it is not signed" "$(refusal unsigned)" "not signed"
check_eq "a call claiming noop gets a 401" \
  "$(forge noop -H 'x-encore-meta-svc-auth-method: noop')" 401
check "and the gateway logs that it does not accept noop" "$(refusal noop)" "does not accept"
check_eq "a made-up signature gets a 401" "$(signed forged "$env_name")" 401
check "and the gateway logs a signature mismatch" "$(refusal forged)" "signature mismatch"
check_eq "a call signed for another environment gets a 401" "$(signed other-env "not-$env_name")" 401
check "and the gateway logs which environment it was for" \
  "$(refusal other-env)" "environment \"not-$env_name\""
bodies=$(for id in unsigned noop forged other-env; do
  jq -c '{code, message}' "$work/forged-$id" 2>/dev/null || cat "$work/forged-$id"
done | sort -u)
check_eq "every refusal has the same generic body" "$(jq -r .code <<<"$bodies" 2>&1)" "unauthenticated"
check_eq "which says nothing of why" \
  "$(cat "$work"/forged-* | grep -ci -e 'signed' -e 'accept' -e 'mismatch' -e 'environment')" "0"

echo "==> secrets"
check_eq "only the supervisor holds the key" \
  "$(holders "$key")" "/encore/bin/supervisor "
check_eq "only the supervisor and the infra proxy hold the database password" \
  "$(holders "$db_password")" "/encore/bin/infra-proxy /encore/bin/supervisor "
# The services' user can read a service's environment, and none of Encore's.
# shellcheck disable=SC2016 # expanded by the container's shell
check_eq "a process of the services' user cannot read the supervisor's or infra proxy's environment" \
  "$("$engine" exec "$run_id-core" sh -c '
    me=$(id -u)
    for p in /proc/[0-9]*; do
      cmd=$(cat "$p/cmdline" 2>/dev/null | tr "\0" " " | cut -d" " -f1)
      case "$cmd" in /encore/*|/app/*) ;; *) continue;; esac
      [ "$p" = /proc/1 ] && cmd="$cmd (pid 1)"
      uid=$(awk "/^Uid:/ { print \$2 }" "$p/status")
      if [ "$uid" != "$me" ]; then echo "$cmd runs as $uid, not $me"; continue; fi
      err=$(cat "$p/environ" 2>&1 >/dev/null)
      case "$err" in
        "") echo "$cmd readable";;
        *"Permission denied"*) echo "$cmd denied";;
        *) echo "$cmd $err";;
      esac
    done | sort | tr "\n" " "')" \
  "/app/accounts/accounts readable /app/users/users readable /encore/bin/infra-proxy denied /encore/bin/supervisor (pid 1) denied "
check "the infra proxy comes with its license" \
  "$("$engine" exec "$run_id-core" head -1 /encore/licenses/infra-proxy/LICENSE 2>&1)" \
  "GNU AFFERO GENERAL PUBLIC LICENSE"
check "and a notice of where its source is" \
  "$("$engine" exec "$run_id-core" grep -h github.com/encoredev /encore/licenses/infra-proxy/NOTICE 2>&1)" \
  "https://github.com/encoredev/encore"

echo "==> restarting billing with another key"
B=http://127.0.0.1:$(start billing "ENCORE_SERVICE_AUTH_KEY=not-$key" "DB_PASSWORD=$db_password")
check "a call signed with another key gets a 401" \
  "$(curl -s "$C/users/call/billing")" "called billing: 401"
check "and billing's gateway logs a signature mismatch" \
  "$(logged "$run_id-billing" '.kind == "internal"')" "signature mismatch"

echo "==> telemetry: starting the OTel Collector"
# The OTel Collector writes what it receives to $otel, as OTLP JSON, one
# export per line, a span's `e2e.run` the x-e2e-run header it came with.
otel=$work/otel
mkdir -p "$otel"
chmod 777 "$otel"
cat >"$otel/config.yaml" <<'YAML'
receivers:
  otlp:
    protocols:
      grpc: {endpoint: "0.0.0.0:4317", include_metadata: true}
      http: {endpoint: "0.0.0.0:4318"}
processors:
  attributes/run:
    actions: [{key: e2e.run, from_context: metadata.x-e2e-run, action: insert}]
exporters:
  file/traces: {path: /out/traces.json, flush_interval: 100ms}
  file/logs: {path: /out/logs.json, flush_interval: 100ms}
service:
  pipelines:
    traces: {receivers: [otlp], processors: [attributes/run], exporters: [file/traces]}
    logs: {receivers: [otlp], exporters: [file/logs]}
YAML
"$engine" run -d --name "$run_id-otelcol" --network "$network" --network-alias otelcol \
  -v "$otel:/out" "$otelcol_image" --config /out/config.yaml >/dev/null

# telemetry <head ratio>: points the containers' config at infra configs of
# their own, with spans recorded at the ratio, sent to the OTel Collector over
# OTLP/gRPC with a header read from the environment, and log records sent to
# it over OTLP/HTTP. New files: a file a container mounted is not replaced.
telemetry() {
  local image
  for image in "${images[@]}"; do
    jq --argjson ratio "$1" '.tracing = {
      sampling: {ratio: $ratio},
      destinations: [{type: "otlp_grpc", endpoint: "http://otelcol:4317",
        headers: {"x-e2e-run": {"$env": "E2E_RUN"}}}]
    } | .logs = {destinations: [{type: "otlp_http", endpoint: "http://otelcol:4318"}]}' \
      "$work/infra.$image.json" >"$work/infra.$image.ratio-$1.json"
    chmod 644 "$work/infra.$image.ratio-$1.json"
  done
  config=(-v "$work/infra.@image@.ratio-$1.json:/etc/encore/infra.config.json:ro"
    -e ENCORE_INFRA_CONFIG_PATH=/etc/encore/infra.config.json -e DB_USERNAME=postgres -e DB_POOL=17 -e DB_NAME=e2e)
}

echo "==> restarting core and billing, sending telemetry"
telemetry 1
secrets+=("E2E_RUN=$run_id")
core=$(start core "${secrets[@]}")
billing=$(start billing "${secrets[@]}")
C=http://127.0.0.1:$core
B=http://127.0.0.1:$billing
# The restarted services listen on loopback ports of their own again.
core_env=$(environs "$run_id-core")
users_addr=$(env_of /app/users/users ENCORE_LISTEN_ADDR)

check_eq "a service's slice names the OTel Collector as its traces destination, its header a secret reference" \
  "$(curl -s "$C/users/config" | decoded | as_text |
    grep '^deployment.observability.tracing.otlp_grpc\.' | grep -v '\.rid: ' | tr "\n" " ")" \
  'deployment.observability.tracing.otlp_grpc.endpoint: "http://otelcol:4317" deployment.observability.tracing.otlp_grpc.headers.key: "x-e2e-run" deployment.observability.tracing.otlp_grpc.headers.value.env: "E2E_RUN" '

# printed <container> <stdout|stderr> <jq filter>: what the filter makes of
# the container's lines in the Encore log format on that stream. The log
# collector prints a line after reading it, so this waits a little for one.
printed() {
  local lines
  for _ in $(seq 30); do
    if [[ $2 == stdout ]]; then
      lines=$("$engine" logs "$1" 2>/dev/null | jq -Rr "fromjson? | $3")
    else
      lines=$("$engine" logs "$1" 2>&1 >/dev/null | jq -Rr "fromjson? | $3")
    fi
    [[ -n $lines ]] && break
    sleep 0.1
  done
  echo "$lines"
}

# OTLP attributes as an object of their values.
attrs='def attrs: map({key, value: .value | (.stringValue // .intValue // .boolValue // .doubleValue)}) | from_entries;'

# spans: every span the OTel Collector received, one JSON object per line.
spans() {
  jq -Rc "$attrs"'fromjson? | .resourceSpans[]? | (.resource.attributes // [] | attrs) as $r
    | .scopeSpans[]? | .scope.name as $scope | .spans[]? | (.attributes // [] | attrs) as $a
    | {service: $r["service.name"], instance: $r["service.instance.id"], $scope, name, kind,
       path: $a["url.path"], target: $a["encore.target.service.name"], gateway: $a["encore.gateway.name"],
       trace: .traceId, span: .spanId,
       parent: (.parentSpanId // ""),
       status: $a["http.response.status_code"], error: $a["error.type"],
       run: $a["e2e.run"]}' \
    "$otel/traces.json" 2>/dev/null
}

# records: every log record the OTel Collector received, one JSON object per
# line.
records() {
  jq -Rc "$attrs"'fromjson? | .resourceLogs[]? | (.resource.attributes // [] | attrs) as $r
    | .scopeLogs[]? | .logRecords[]?
    | {service: $r["service.name"], body: .body.stringValue, trace: (.traceId // ""), span: (.spanId // "")}' \
    "$otel/logs.json" 2>/dev/null
}

# received <spans|records> <jq condition>: those the OTel Collector received
# that meet the condition. They arrive once a batch is exported, so this waits
# up to 20s for some.
received() {
  local got
  for _ in $(seq 100); do
    got=$("$1" | jq -c "select($2)")
    [[ -n $got ]] && break
    sleep 0.2
  done
  echo "$got"
}

# field <name>: that field of each JSON object on stdin, one per line.
field() { jq -r ".$1"; }

# hex <bytes>: that many random bytes in hex.
hex() { od -An -tx1 -N"$1" /dev/urandom | tr -d ' \n'; }

curl -s -o /dev/null "$C/users/call/billing"
curl -s -o /dev/null "$C/users/call/accounts"
check_eq "a service's line in the Encore log format is printed on the container's stdout, as its service's" \
  "$(printed "$run_id-core" stdout 'select(.message == "handled GET /users/call/billing") | ."service.name"')" users
check_eq "a plain line is printed wrapped, its text the message, with no level, as its service's" \
  "$(printed "$run_id-core" stderr \
    'select(.message | strings | endswith(" users listening on '"$users_addr"'"))
      | "\(."service.name") \(.level // "no level")"')" "users no level"
check_eq "the supervisor's own lines are printed among them, as the supervisor's" \
  "$(printed "$run_id-core" stderr 'select(.message == "ready") | "\(."service.name") \(.unit)"' |
    sort -u | tr "\n" " ")" \
  "encore.supervisor accounts encore.supervisor infra-proxy encore.supervisor users "

for line in "users handled GET /users/call/billing" "billing handled GET /billing/hello"; do
  check_eq "the OTel Collector receives the ${line%% *} service's log records, under its service" \
    "$(received records ".body == \"${line#* }\"" | field service)" "${line%% *}"
done

# Kind 2 is SERVER, 3 CLIENT. Match by trace and parent IDs; names may
# omit a path when no route template is available.
root=$(received spans '.path == "/users/call/billing" and .parent == "" and .kind == 2')
check_eq "public ingress identifies the supervisor and logical gateway" \
  "$(jq -r '"\(.service) \(.scope) \(.gateway) \(.status)"' <<<"$root")" "encore.supervisor encore.runtime api 200"
trace=$(field trace <<<"$root")
sent=$(received spans ".trace == \"$trace\" and .parent == \"$(field span <<<"$root")\" and .kind == 3")
check_eq "the gateway forwards under its own resource" \
  "$(jq -r '"\(.service) \(.scope) \(.target) \(.instance)"' <<<"$sent")" \
  "encore.supervisor encore.runtime users $(field instance <<<"$root")"
check_eq "the line the service printed for it carries its trace and the client span" \
  "$(received records '.body == "handled GET /users/call/billing"' | jq -r '"\(.trace) \(.span)"')" \
  "$trace $(field span <<<"$sent")"
egress=$(received spans ".trace == \"$trace\" and .parent == \"$(field span <<<"$sent")\" and .kind == 2 and .target == \"billing\"")
relay=$(received spans ".trace == \"$trace\" and .parent == \"$(field span <<<"$egress")\" and .kind == 3")
dest=$(received spans ".trace == \"$trace\" and .parent == \"$(field span <<<"$relay")\" and .kind == 2")
check_eq "remote forwarding appears under the source supervisor" \
  "$(jq -r '"\(.service) \(.scope) \(.target) \(.instance)"' <<<"$relay")" \
  "encore.supervisor encore.runtime billing $(field instance <<<"$root")"
check_eq "the destination supervisor receives the relay's client context" \
  "$(jq -r '"\(.service) \(.scope) \(.target) \(.path)"' <<<"$dest")" \
  "encore.supervisor encore.runtime billing /billing/hello"
if [[ $(field instance <<<"$dest") == "$(field instance <<<"$root")" ]]; then
  echo "FAIL: different supervisors share the same service.instance.id" >&2
  failures=$((failures+1))
fi

root=$(received spans '.path == "/users/call/accounts" and .parent == "" and .kind == 2')
sent=$(received spans ".trace == \"$(field trace <<<"$root")\" and .parent == \"$(field span <<<"$root")\" and .kind == 3")
check_eq "a local call is received by the same supervisor on the prefixed path" \
  "$(received spans ".trace == \"$(field trace <<<"$root")\" and .parent == \"$(field span <<<"$sent")\" and .kind == 2 and .target == \"accounts\"" |
    jq -r '"\(.path) \(.service) \(.instance) \(.status)"')" \
  "/accounts/accounts/hello encore.supervisor $(field instance <<<"$root") 200"

check_eq "a forged call gets a 401" "$(forge traced -H 'x-encore-meta-svc-auth-method: noop')" 401
check_eq "and a supervisor span records that it was unauthenticated" \
  "$(received spans '.path == "/billing/secret" and .status == "401"' | jq -r '"\(.service) \(.status) \(.error)"')" \
  "encore.supervisor 401 unauthenticated"

client_trace=$(hex 16)
client_span=$(hex 8)
curl -s -o /dev/null -H "traceparent: 00-$client_trace-$client_span-01" "$C/users/traced"
check_eq "a public request continues its client's trace" \
  "$(received spans '.path == "/users/traced" and .kind == 2' | jq -r '"\(.trace) \(.parent)"')" \
  "$client_trace $client_span"

check_eq "every span arrives with the header's value, read from the environment" \
  "$(spans | field run | sort -u)" "$run_id"

echo "==> stopping core right after a request"
curl -s -o /dev/null "$C/users/last"
"$engine" stop -t 30 "$run_id-core" >/dev/null
check_eq "its span still reaches the OTel Collector" \
  "$(received spans '.path == "/users/last" and .kind == 2' | field service)" encore.supervisor
check_eq "and so does the line its service printed" \
  "$(received records '.body == "handled GET /users/last"' | field service)" users

echo "==> restarting core, recording no trace"
telemetry 0
C=http://127.0.0.1:$(start core "${secrets[@]}")
traceparent=$(curl -s "$C/users/unsampled" |
  grep -oE 'traceparent=00-[0-9a-f]{32}-[0-9a-f]{16}-[0-9a-f]{2}' || true)
check_eq "the service is still handed a valid trace context, unsampled" "${traceparent##*-}" 00
# billing still records every trace: once its span arrives, core's would have.
curl -s -o /dev/null "$B/billing/sampled"
received spans '.path == "/billing/sampled" and .kind == 2' >/dev/null
check_eq "and the request's trace never reaches the OTel Collector" \
  "$(spans | jq -c 'select(.path == "/users/unsampled")')" ""

echo
if [[ $failures -gt 0 ]]; then
  echo "$failures check(s) failed"
  exit 1
fi
echo "all checks passed"
