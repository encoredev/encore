#!/bin/sh
# Smoke test for a runtime image, run inside it:
#
#   docker run --rm -v "$PWD/smoke.sh:/smoke.sh:ro" \
#     -v "$RUNTIMES:/encore-runtimes:ro" IMAGE sh /smoke.sh 24 3.14t nonroot
#
# It checks the image's user (`nonroot`, uid 65532, or `root`) and that its
# home is writable, the image's Node major and Python minor (free-threaded for
# a `t` one), that Bun runs, that Python has its usual modules and a CA store, and,
# for each of Encore's SDK runtimes mounted at /encore-runtimes (an
# installation's `runtimes/` for the image's platform), that it loads. A
# runtime that isn't mounted is reported and skipped.
set -eu

node_major=$1
python=$2
user=$3
free_threaded=false
case "$python" in *t) free_threaded=true; python=${python%t} ;; esac
runtimes=/encore-runtimes

fail() { echo "smoke: $*" >&2; exit 1; }

case "$user" in
  nonroot) uid=65532 home=/home/nonroot ;;
  root) uid=0 home=/root ;;
  *) fail "unknown user $user" ;;
esac
[ "$(id -u)" = "$uid" ] || fail "runs as uid $(id -u), want $uid ($user)"
[ "$(id -g)" = "$uid" ] || fail "runs as gid $(id -g), want $uid ($user)"
[ "${HOME:-}" = "$home" ] || fail "HOME is ${HOME:-unset}, want $home"
touch "$HOME/.smoke" && rm "$HOME/.smoke" || fail "HOME ($HOME) isn't writable"
echo "user $(id -un) ($(id -u)), home $HOME"

version=$(node --version)
case "$version" in "v$node_major."*) ;; *) fail "node is $version, want $node_major" ;; esac
npm --version >/dev/null
bun --version >/dev/null
bunx --version >/dev/null
echo "node $version, bun $(bun --version)"

python - "$python" "$free_threaded" <<'EOF'
import sys, sysconfig
want, free_threaded = sys.argv[1], sys.argv[2] == "true"
have = f"{sys.version_info.major}.{sys.version_info.minor}"
assert have == want, f"python is {have}, want {want}"
assert bool(sysconfig.get_config_var("Py_GIL_DISABLED")) == free_threaded, "wrong build"
if free_threaded:
    assert not sys._is_gil_enabled(), "the GIL is enabled"
import bz2, ctypes, hashlib, json, lzma, sqlite3, ssl, uuid, zlib, zoneinfo
# The default CA file has the bundle (a lazily loaded CA directory counts none).
context = ssl.create_default_context()
context.load_verify_locations(ssl.get_default_verify_paths().openssl_cafile)
assert context.cert_store_stats()["x509_ca"] > 0, "no CA certificates"
zoneinfo.ZoneInfo("Europe/Stockholm")
print(f"python {sys.version.split()[0]}{'t' if free_threaded else ''}")
EOF
python3 --version >/dev/null
pip --version >/dev/null

js="$runtimes/js/encore-runtime.node"
if [ -f "$js" ]; then
  node -e "process.dlopen({ exports: {} }, process.argv[1])" "$js"
  bun -e "require(process.argv[1])" "$js"
  echo "loaded $js"
else
  echo "skipped: no $js"
fi

if [ "$free_threaded" = true ]; then
  py="$runtimes/python/cp$(echo "$python" | tr -d .)t/_encore_runtime.so"
else
  py="$runtimes/python/_encore_runtime.abi3.so"
fi
if [ -f "$py" ]; then
  python - "$py" <<'EOF'
import importlib.machinery, importlib.util, sys
path = sys.argv[1]
loader = importlib.machinery.ExtensionFileLoader("_encore_runtime", path)
spec = importlib.util.spec_from_file_location("_encore_runtime", path, loader=loader)
loader.exec_module(importlib.util.module_from_spec(spec))
EOF
  echo "loaded $py"
else
  echo "skipped: no $py"
fi
echo "ok"
