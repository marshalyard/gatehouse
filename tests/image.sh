#!/usr/bin/env bash
# Checks the container image: builds it, unless one is named, and runs it as it is meant to be.
set -euo pipefail

cd "$(dirname "$0")/.."
image=${1:-}
if [ -z "$image" ]; then
  image=gatehouse:test
  docker build -q -t "$image" . >/dev/null
fi

name=gatehouse-test-$$
work=$(mktemp -d)
cleanup() {
  docker rm -f "$name" >/dev/null 2>&1 || true
  rm -rf "$work"
}
trap cleanup EXIT

fail() {
  echo "FAIL: $1" >&2
  docker logs "$name" >&2 2>&1 || true
  exit 1
}

# No roundhouse is there: what gatehouse does itself shows without one.
cat >"$work/config.yaml" <<'EOF'
roundhouse: { url: "http://127.0.0.1:1" }
hosts: { shop.example: { tenant: shop } }
tenants:
  shop:
    routes:
      all: { host: shop.example, path: /*, to: web, access: public }
EOF
chmod 755 "$work"
chmod 644 "$work"/*

docker run -d --name "$name" -p 127.0.0.1::8040 -p 127.0.0.1::8041 -v "$work:/etc/gatehouse:ro" \
  --read-only --cap-drop ALL "$image" >/dev/null
url=http://$(docker port "$name" 8040/tcp | head -1)
manage=http://$(docker port "$name" 8041/tcp | head -1)
for _ in $(seq 100); do
  curl -sf "$manage/readyz" >/dev/null 2>&1 && break
  sleep 0.2
done
curl -sf "$manage/readyz" >/dev/null || fail "not ready"

status() { curl -s -o /dev/null -w '%{http_code}' -H "host: $1" "$url/"; }
[ "$(status other.example)" = 404 ] || fail "an unknown host must be 404"
[ "$(status shop.example)" = 503 ] || fail "without roundhouse it must be 503"

docker stop -t 20 "$name" >/dev/null
[ "$(docker inspect -f '{{.State.ExitCode}}' "$name")" = 0 ] || fail "did not stop cleanly"
echo "ok: $image"
