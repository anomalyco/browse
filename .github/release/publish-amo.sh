#!/usr/bin/env bash
# publish-amo.sh <build dir>: submit a listed Firefox extension. Mozilla distributes the signed add-on.
# The download action has verified SHA256SUMS against the build job's digest. Never execute either archive.
. "$(dirname "$0")/lib.sh"

build=${1:?Usage: publish-amo.sh <build dir>}
stable_version "${BROWSE_VERSION:-}" || die "Not a stable version: ${BROWSE_VERSION:-<empty>}"
[ "${AMO_CHANNEL:-listed}" = listed ] || die "AMO_CHANNEL must be listed"
id=browse@opencode.ai
zip="$build/browse-firefox-$BROWSE_VERSION.zip"
source_zip="$build/browse-firefox-source-$BROWSE_VERSION.zip"
for file in "$zip" "$source_zip"; do
  test -s "$file" || die "Missing or empty $file"
  verify_attestation "$file"
  unzip -tq "$file" > /dev/null || die "Invalid archive: $file"
done
check_manifest() {
  unzip -p "$1" "$2" | jq -e --arg version "$BROWSE_VERSION" --arg id "$id" \
    '.version == $version and .browser_specific_settings.gecko.id == $id' > /dev/null ||
    die "Expected $id version $BROWSE_VERSION in $1/$2"
}
check_manifest "$zip" manifest.json
check_manifest "$source_zip" firefox-ext/manifest.json
unzip -p "$source_zip" BUILD.md > /dev/null || die "Missing BUILD.md in $source_zip"

if dry_run; then
  summary "### Mozilla Add-ons (dry run)" "Would submit $(basename "$zip") and $(basename "$source_zip") for $id (listed)."
  exit 0
fi

: "${AMO_JWT_ISSUER:?Set AMO_JWT_ISSUER}" "${AMO_JWT_SECRET:?Set AMO_JWT_SECRET}"
base=https://addons.mozilla.org
if [ -n "${AMO_API_BASE:-}" ]; then
  # Loopback fake for tests only. Never follow redirects with an Authorization header.
  [[ "$AMO_API_BASE" =~ ^http://127\.0\.0\.1:[0-9]+$ ]] || die "AMO_API_BASE must be a loopback test server"
  base=$AMO_API_BASE
fi
api=$base/api/v5/addons
addon="addon/$id/"
version="${addon}versions/$BROWSE_VERSION/"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
response=$work/response

# AMO requires a unique HS256 token per request. Keep credentials and JWTs off argv and out of logs.
auth_header() {
  python3 -I - <<'PY'
import base64, hmac, json, os, secrets, time

def encode(data):
    return base64.urlsafe_b64encode(data).rstrip(b'=')

now = int(time.time())
claims = dict(iss=os.environ["AMO_JWT_ISSUER"], jti=secrets.token_hex(16), iat=now, exp=now + 240)
token = encode(b'{"alg":"HS256","typ":"JWT"}') + b'.' + encode(json.dumps(claims).encode())
signature = hmac.digest(os.environ["AMO_JWT_SECRET"].encode(), token, "sha256")
print("Authorization: JWT", (token + b'.' + encode(signature)).decode())
PY
}

request() {
  local method=$1 route=$2
  shift 2
  auth_header > "$work/auth"
  code=$(curl -q -sS --max-time 90 -o "$response" -w '%{http_code}' -X "$method" "$api/$route" -H "@$work/auth" "$@")
  case "$method:$code" in
    GET:404|*:2??) return ;;
  esac
  die "AMO $method $route failed ($code). Check listing fields and permissions in the Developer Hub: $(jq -c . "$response")"
}

check_version() {
  jq -e --arg v "$BROWSE_VERSION" '.version == $v and .channel == "listed"' "$response" > /dev/null ||
    die "AMO returned a different version or channel; expected $BROWSE_VERSION (listed)"
  state=$(jq -r '.file.status // .status // "unknown"' "$response")
  if jq -e '.is_disabled' "$response" > /dev/null; then die "AMO disabled $BROWSE_VERSION"; fi
  case "$state" in
    public|unreviewed|awaiting-review|nominated|incomplete) ;;
    *) die "AMO version $BROWSE_VERSION has status $state; check the Developer Hub before releasing again." ;;
  esac
}

# A 404 on a version alone doesn't tell us whether the add-on exists. Authors can also see pending versions.
request GET "$addon"
new=false
if [ "$code" = 404 ]; then
  new=true
else
  jq -e --arg id "$id" '.guid == $id and (.is_disabled | not) and
    (.status != "disabled" and .status != "rejected" and .status != "deleted")' "$response" > /dev/null ||
    die "Unexpected or disabled AMO listing for $id; check the Developer Hub."
  request GET "$version"
fi

if [ "$code" = 404 ]; then
  request POST upload/ -F "upload=@$zip" -F channel=listed
  uuid=$(jq -r '.uuid // empty' "$response")
  [[ "$uuid" =~ ^[a-zA-Z0-9-]+$ ]] || die "Invalid AMO upload uuid"
  # Only automated validation is synchronous. Never poll the review queue.
  for ((attempt = 0; attempt < 60; attempt++)); do
    jq -e '.processed == true' "$response" > /dev/null && break
    sleep "${AMO_POLL_SECONDS:-5}"
    request GET "upload/$uuid/"
    [ "$code" = 200 ] || die "AMO upload $uuid disappeared"
  done
  jq -e '.processed == true' "$response" > /dev/null || die "Timed out validating AMO upload $uuid"
  jq -e '.valid == true' "$response" > /dev/null ||
    die "AMO validation failed: $(jq -c '.validation.messages' "$response")"
  jq -e --arg v "$BROWSE_VERSION" '.version == $v and .channel == "listed"' "$response" > /dev/null ||
    die "AMO validated an unexpected version or channel"

  if [ "$new" = true ]; then
    # API v5 requires JSON for nested metadata. Source cannot be nested; PATCH the exact version below.
    metadata=$(jq -cn --arg upload "$uuid" '{
      default_locale: "en-US",
      name: {"en-US": "OpenCode Browse"},
      summary: {"en-US": "Let your coding agent use Firefox tabs you share through the local browse relay."},
      categories: {firefox: ["web-development"]},
      version: {
        upload: $upload, license: "MIT", compatibility: ["firefox"],
        approval_notes: "See BUILD.md and store/firefox-listing.md in the source archive. Pair with browse firefox --webext."
      }
    }')
    request POST addon/ -H 'Content-Type: application/json' --data "$metadata"
    jq -e --arg id "$id" '.guid == $id' "$response" > /dev/null || die "AMO created an unexpected add-on"
    request PATCH "$version" -F "source=@$source_zip"
  else
    request POST "${addon}versions/" -F "upload=$uuid" -F license=MIT -F "source=@$source_zip"
  fi
else
  check_version
  # Resume if the first submission succeeded but the separate source upload failed.
  if jq -e 'has("source") and .source == null' "$response" > /dev/null; then
    request PATCH "$version" -F "source=@$source_zip"
  fi
fi

check_version
jq -e '.source | type == "string" and length > 0' "$response" > /dev/null ||
  die "AMO did not confirm the source for $BROWSE_VERSION; check the Developer Hub and rerun."
summary "### Mozilla Add-ons" "$id $BROWSE_VERSION (listed): $state. Source attached."
if [ "$state" != public ]; then
  summary "Follow review and complete any missing listing fields in the [Developer Hub](https://addons.mozilla.org/developers/)."
fi
