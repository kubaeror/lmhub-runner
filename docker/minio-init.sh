#!/bin/sh
# Idempotent MinIO bootstrap for the Arena private/preview buckets.
#
# The container is a one-shot `minio-init` service (pgsty/mc). It waits for
# MinIO, creates the buckets, creates the two least-privilege users and applies
# the checked-in policies. It is safe to re-run: users are updated in place,
# policies are replaced, and buckets are created with --ignore-existing.
#
# Managed-user cleanup: every user attached to `arena-backend`,
# `arena-display` or `arena-backend-dev-public` is owned by this script. After
# the current users are created, any other user attached to those policies is
# removed (or disabled if removal fails). This makes an access-key ID change
# revoke the old user instead of leaving it enabled. Users not attached to
# these policies are never touched.
#
# Secrets are read from the environment and are never printed. Do not add
# `set -x`. `mc alias set` and `mc admin user add` receive credentials on stdin,
# never in argv, and their output is redirected to /dev/null. The only output
# is bucket/user names and the final summary.
#
# Required env:
#   MINIO_ENDPOINT, MINIO_ROOT_USER, MINIO_ROOT_PASSWORD
#   MINIO_ACCESS_KEY_ID, MINIO_SECRET_ACCESS_KEY          (backend)
#   MINIO_DISPLAY_ACCESS_KEY, MINIO_DISPLAY_SECRET_KEY    (display, read-only)
#   MINIO_PRIVATE_BUCKET, MINIO_PREVIEW_BUCKET
# Optional:
#   MINIO_CREATE_PUBLIC_BUCKET=1 + MINIO_PUBLIC_BUCKET    (local dev only)
#   MC_CONFIG_DIR (default /tmp/mc)

set -eu
umask 077

fail() {
    printf 'minio-init: %s\n' "$*" >&2
    exit 1
}

log() {
    printf 'minio-init: %s\n' "$*"
}

on_exit() {
    status=$?
    if [ "$status" -ne 0 ]; then
        printf 'minio-init: failed with exit %s\n' "$status" >&2
    fi
}
trap on_exit EXIT

require() {
    # The variable name is a literal from the call sites below.
    eval "value=\${$1:-}"
    if [ -z "$value" ]; then
        fail "$1 is required"
    fi
}

for name in \
    MINIO_ENDPOINT \
    MINIO_ROOT_USER \
    MINIO_ROOT_PASSWORD \
    MINIO_ACCESS_KEY_ID \
    MINIO_SECRET_ACCESS_KEY \
    MINIO_DISPLAY_ACCESS_KEY \
    MINIO_DISPLAY_SECRET_KEY \
    MINIO_PRIVATE_BUCKET \
    MINIO_PREVIEW_BUCKET
do
    require "$name"
done

[ "$MINIO_ACCESS_KEY_ID" != "$MINIO_DISPLAY_ACCESS_KEY" ] \
    || fail "MINIO_ACCESS_KEY_ID and MINIO_DISPLAY_ACCESS_KEY must differ"

# The policies are checked in with these resource names. Refuse to create a
# misleading user rather than silently granting access to the wrong bucket.
[ "$MINIO_PRIVATE_BUCKET" = "lmhub-arena-private" ] \
    || fail "MINIO_PRIVATE_BUCKET must be lmhub-arena-private (update docker/minio-policies/backend.json to change it)"
[ "$MINIO_PREVIEW_BUCKET" = "lmhub-arena-preview" ] \
    || fail "MINIO_PREVIEW_BUCKET must be lmhub-arena-preview (update docker/minio-policies/*.json to change it)"

CREATE_PUBLIC="${MINIO_CREATE_PUBLIC_BUCKET:-0}"
PUBLIC_BUCKET="${MINIO_PUBLIC_BUCKET:-lmhub-cache}"
if [ "$CREATE_PUBLIC" = "1" ]; then
    [ "$PUBLIC_BUCKET" = "lmhub-cache" ] \
        || fail "MINIO_PUBLIC_BUCKET must be lmhub-cache (update docker/minio-policies/backend-dev-public.json to change it)"
fi

[ -r /policies/backend.json ] || fail "/policies/backend.json is not readable"
[ -r /policies/display.json ] || fail "/policies/display.json is not readable"
if [ "$CREATE_PUBLIC" = "1" ]; then
    [ -r /policies/backend-dev-public.json ] \
        || fail "/policies/backend-dev-public.json is not readable"
fi

MC_CONFIG_DIR="${MC_CONFIG_DIR:-/tmp/mc}"
export MC_CONFIG_DIR
mkdir -p "$MC_CONFIG_DIR"
chmod 700 "$MC_CONFIG_DIR" 2>/dev/null || true

MINIO_ENDPOINT="${MINIO_ENDPOINT%/}"
if [ -z "$MINIO_ENDPOINT" ]; then
    fail "MINIO_ENDPOINT must not be empty"
fi

# Wait for MinIO. `depends_on: service_healthy` normally covers this; the retry
# loop also handles a healthy endpoint that is still finishing startup or a
# compose invocation without health propagation. Credentials go through stdin.
attempt=0
while [ "$attempt" -lt 60 ]; do
    if printf '%s\n%s\n' "$MINIO_ROOT_USER" "$MINIO_ROOT_PASSWORD" \
        | mc alias set local "$MINIO_ENDPOINT" >/dev/null 2>&1 \
        && mc ready local >/dev/null 2>&1
    then
        break
    fi
    attempt=$((attempt + 1))
    sleep 2
done
if ! mc ready local >/dev/null 2>&1; then
    fail "MinIO at $MINIO_ENDPOINT was not ready after 120s"
fi
log "MinIO is ready at $MINIO_ENDPOINT"

ensure_bucket() {
    bucket=$1
    mc mb --ignore-existing "local/$bucket" >/dev/null
    # Private/preview are never anonymous; keep the bucket ACL deterministic.
    mc anonymous set none "local/$bucket" >/dev/null 2>&1 || true
    log "bucket $bucket ready"
}

ensure_bucket "$MINIO_PRIVATE_BUCKET"
ensure_bucket "$MINIO_PREVIEW_BUCKET"
if [ "$CREATE_PUBLIC" = "1" ]; then
    ensure_bucket "$PUBLIC_BUCKET"
fi

# Replacing a policy is idempotent: mc admin policy create updates an existing
# policy with the same name.
mc admin policy create local arena-backend /policies/backend.json >/dev/null
mc admin policy create local arena-display /policies/display.json >/dev/null
log "policies arena-backend and arena-display applied"

# mc admin user add also updates the secret when the user already exists.
# Credentials are piped so they cannot appear in the process argv.
printf '%s\n%s\n' "$MINIO_ACCESS_KEY_ID" "$MINIO_SECRET_ACCESS_KEY" \
    | mc admin user add local >/dev/null
printf '%s\n%s\n' "$MINIO_DISPLAY_ACCESS_KEY" "$MINIO_DISPLAY_SECRET_KEY" \
    | mc admin user add local >/dev/null
mc admin policy attach local arena-backend --user "$MINIO_ACCESS_KEY_ID" >/dev/null
mc admin policy attach local arena-display --user "$MINIO_DISPLAY_ACCESS_KEY" >/dev/null
log "users $MINIO_ACCESS_KEY_ID (read/write private+preview) and $MINIO_DISPLAY_ACCESS_KEY (read-only preview) ready"

if [ "$CREATE_PUBLIC" = "1" ]; then
    # Local dev uses MinIO for the public metrics bucket too. Production uses
    # the existing SeaweedFS lmhub-cache, so this policy is never created there.
    mc admin policy create local arena-backend-dev-public /policies/backend-dev-public.json >/dev/null
    mc admin policy attach local arena-backend-dev-public --user "$MINIO_ACCESS_KEY_ID" >/dev/null
    log "dev public bucket $PUBLIC_BUCKET is readable/writable by $MINIO_ACCESS_KEY_ID"
else
    # A previous dev run may have attached the public policy to this user.
    # Detach it so a production-style run cannot retain dev-only access.
    mc admin policy detach local arena-backend-dev-public --user "$MINIO_ACCESS_KEY_ID" >/dev/null 2>&1 || true
fi

# Parse the user names from the policy-entity JSON without jq (the mc image is
# minimal). The response is JSON lines containing one or more `"users":[...]`
# arrays; `groups` is ignored because this script manages users only.
managed_entities=$(mc admin policy entities local \
    --policy arena-backend \
    --policy arena-display \
    --policy arena-backend-dev-public \
    --json) || fail "cannot list users attached to the Arena policies"

managed_users=$(
    printf '%s\n' "$managed_entities" | while IFS= read -r line; do
        rest=$line
        while :; do
            case "$rest" in
                *'"users":['*) ;;
                *) break ;;
            esac
            rest=${rest#*'"users":['}
            list=${rest%%]*}
            rest=${rest#*]}
            old_ifs=$IFS
            IFS=,
            for user in $list; do
                IFS=$old_ifs
                user=${user#\"}
                user=${user%\"}
                user=$(printf '%s' "$user" | tr -d '[:space:]')
                [ -n "$user" ] && printf '%s\n' "$user"
                IFS=,
            done
            IFS=$old_ifs
        done
    done | sort -u
)

# Remove stale users that still carry one of the Arena policies. This covers
# both an access-key ID change and a rotation where only one role changes.
for user in $managed_users; do
    if [ "$user" = "$MINIO_ACCESS_KEY_ID" ] || [ "$user" = "$MINIO_DISPLAY_ACCESS_KEY" ]; then
        continue
    fi
    if mc admin user remove local "$user" >/dev/null 2>&1; then
        log "revoked stale managed user $user"
    elif mc admin user disable local "$user" >/dev/null 2>&1; then
        log "disabled stale managed user $user"
    else
        fail "could not revoke stale managed user $user"
    fi
done

log "done"
