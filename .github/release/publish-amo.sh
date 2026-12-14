#!/usr/bin/env bash
# publish-amo.sh <build dir> [<out dir>]: uploads browse-firefox-<BROWSE_VERSION>.zip to Mozilla Add-ons (AMO)
# through the Add-ons API v5 and curl, authenticating with an HS256 JWT built with openssl (no Node or web-ext).
#
# Environment: AMO_ADDON_ID and optional AMO_CHANNEL (repository variables; channel defaults to unlisted, or listed),
# AMO_JWT_ISSUER and AMO_JWT_SECRET (read from AWS Secrets Manager by the release workflow), GH_TOKEN and
# GITHUB_REPOSITORY (for Sigstore attestation verification).
# Idempotent: checks GET /api/v5/addons/addon/<guid>/versions/<version>/ first. If this version is already signed,
# published, or awaiting review on AMO, nothing is uploaded again; for unlisted builds with <out dir>, the signed
# browse-firefox-<BROWSE_VERSION>.xpi is downloaded, verified byte-for-byte against the attested build zip (allowing
# only Mozilla's META-INF/ signing additions), and checksummed via write-checksums.sh.
# Requires browse-firefox-source-<BROWSE_VERSION>.zip in <build dir>, attests it, and attaches it as the version
# source archive when creating the version.
# A dry run checks both zips and manifest (and with credentials also checks version status), but uploads nothing.
# AMO_API_BASE points it at a local fake for testing; it only accepts loopback http URLs, so a changed variable can't
# send credentials anywhere else.
. "$(dirname "$0")/lib.sh"

endpoint() {
  local value=$1 fallback=$2
  if [ -z "$value" ]; then
    printf '%s' "$fallback"
    return
  fi
  [[ "$value" =~ ^http://(127\.0\.0\.1|localhost|\[::1\])(:[0-9]+)?(/.*)?$ ]] ||
    die "AMO_API_BASE may only point at a loopback http server (a local fake); got $value"
  printf '%s' "${value%/}"
}

b64url() {
  openssl base64 -A | tr '+/' '-_' | tr -d '='
}

# Mint a fresh HS256 JWT per request (AMO rejects tokens whose exp - iat > 300s) and write the Authorization header
# to a private file inside $work so curl never receives the token on argv.
write_auth_header() {
  local now jti header payload sig jwt
  now=$(date +%s)
  jti=$(openssl rand -hex 16)
  header=$(printf '%s' '{"alg":"HS256","typ":"JWT"}' | b64url)
  payload=$(jq -cjn \
    --arg iss "$AMO_JWT_ISSUER" \
    --arg jti "$jti" \
    --argjson iat "$now" \
    --argjson exp "$((now + 240))" \
    '{iss: $iss, jti: $jti, iat: $iat, exp: $exp}' | b64url)
  sig=$(printf '%s.%s' "$header" "$payload" | openssl dgst -sha256 -hmac "$AMO_JWT_SECRET" -binary | b64url)
  jwt="$header.$payload.$sig"
  if [ -n "${GITHUB_ACTIONS:-}" ]; then echo "::add-mask::$jwt"; fi
  printf 'Authorization: JWT %s\n' "$jwt" > "$work/auth"
}

# error_detail <file>: extracts AMO's error message on one line, falling back to the first 500 bytes of the response.
error_detail() {
  local detail
  detail=$(jq -r '
    if type == "object" then
      if (.detail // "") != "" then (.detail | tostring)
      elif (.message // "") != "" then (.message | tostring)
      else to_entries
        | map("\(.key): \(if (.value | type) == "array" then (.value | map(tostring) | join(", ")) else (.value | tostring) end)")
        | join("; ")
      end
    else tostring end
  ' "$1" 2> /dev/null) || detail=""
  [ -n "$detail" ] || detail=$(head -c 500 "$1")
  printf '%s' "$detail"
}

# validation_errors <file>: formats AMO linter/submission validation.messages on one line.
validation_errors() {
  local detail
  detail=$(jq -r '
    def fmt:
      (if (.id | type) == "array" then (.id | join(".")) else (.id // "error" | tostring) end) as $id
      | (if (.description | type) == "array" then (.description | join(" ")) else (.description // "" | tostring) end) as $desc
      | [$id, (.message // ""), $desc] | map(select(. != "")) | join(": ");
    ([(.validation.messages // [])[] | select((.type // "error") == "error" or .fatal == true or (.type // "") == "") | fmt]
      | if length > 0 then . else [(.validation.messages // [])[] | fmt] end)
    | join("; ")
  ' "$1" 2> /dev/null) || detail=""
  [ -n "$detail" ] || detail="unknown validation failure"
  printf '%s' "$detail"
}

http_code=""
# request <method> <url> [curl args...]: writes the response body to $work/response and sets http_code.
# Kept out of command substitution so write_auth_header's ::add-mask:: goes straight to stdout without polluting output.
request() {
  local method=$1 url=$2
  shift 2
  write_auth_header
  http_code=$(curl -sS -o "$work/response" -w '%{http_code}' -X "$method" "$url" -H "@$work/auth" "$@")
}

# call <method> <url> [curl args...]: runs request and dies on HTTP >= 300; leaves the body in $work/response.
call() {
  local method=$1 url=$2
  shift 2
  request "$method" "$url" "$@"
  if [ "$http_code" -ge 300 ]; then
    die "$method ${url#"$api"} failed: $http_code $(error_detail "$work/response")"
  fi
}

# wait_for_signed <version ref> <json file>: polls version detail until the unlisted file is signed (status == public
# and file.url is non-empty), updating <json file> with the final version payload.
wait_for_signed() {
  local version_ref=$1 json_file=$2 attempt is_disabled file_status file_url
  is_disabled=$(jq -r '.is_disabled // false' "$json_file")
  file_status=$(jq -r '.file.status // empty' "$json_file")
  file_url=$(jq -r '.file.url // empty' "$json_file")

  for ((attempt = 0; attempt < max_polls; attempt++)); do
    if [ "$is_disabled" = true ] || [ "$file_status" = disabled ]; then
      die "$BROWSE_VERSION was disabled or rejected by AMO; check the Developer Hub and bump the version before releasing again."
    fi
    if [ "$file_status" = public ] && [ -n "$file_url" ]; then
      return 0
    fi
    sleep "$poll"
    call GET "$addon_url/versions/$version_ref/"
    cp "$work/response" "$json_file"
    is_disabled=$(jq -r '.is_disabled // false' "$json_file")
    file_status=$(jq -r '.file.status // empty' "$json_file")
    file_url=$(jq -r '.file.url // empty' "$json_file")
  done

  if [ "$is_disabled" = true ] || [ "$file_status" = disabled ]; then
    die "$BROWSE_VERSION was disabled or rejected by AMO; check the Developer Hub and bump the version before releasing again."
  fi
  if [ "$file_status" = public ] && [ -n "$file_url" ]; then
    return 0
  fi
  die "Timed out waiting for AMO to sign $BROWSE_VERSION (last file status: ${file_status:-unknown}); rerun this job once signing finishes."
}

# unpack_safe <archive> <dest> <entries file>: validates archive entries (no traversal, symlinks, special files,
# or duplicates), unpacks regular files into <dest> preserving original entry names, verifies the unpacked file
# tree matches the ZIP's original entry names byte-for-byte, and writes sorted regular-file entry names to <entries file>.
unpack_safe() {
  local archive=$1 dest=$2 entries_out=$3
  local header declared_count entry_count listing_count
  local dups mode entry line bad zip_files unpacked_files
  local list_file="$work/unpack-listing.txt"
  local entry_file="$work/unpack-entries.txt"
  local unpacked_list="$work/unpacked-files.txt"

  unzip -tq "$archive" > /dev/null 2>&1 || die "Invalid zip archive: $archive"

  header=$(unzip -Z -h "$archive" 2> /dev/null) || die "Could not inspect zip archive: $archive"
  declared_count=$(printf '%s\n' "$header" | sed -n 's/.*number of entries: \([0-9][0-9]*\).*/\1/p')
  [[ "$declared_count" =~ ^[1-9][0-9]*$ ]] || die "Archive $archive has no entries"

  unzip -Z -1 "$archive" > "$entry_file" 2> /dev/null || die "Could not list entries in $archive"
  entry_count=$(wc -l < "$entry_file" | tr -d '[:space:]')
  [ "$entry_count" = "$declared_count" ] || die "Archive $archive contains malformed entry listing"

  unzip -Z -s "$archive" 2> /dev/null | sed '1,2d;$d' > "$list_file" || die "Could not read entry metadata in $archive"
  listing_count=$(wc -l < "$list_file" | tr -d '[:space:]')
  [ "$listing_count" = "$declared_count" ] || die "Archive $archive metadata count mismatch ($listing_count vs $declared_count)"

  zip_files=0
  while IFS= read -r entry; do
    case "$entry" in
      ""|/*|*\\*|*//*|.|..|./*|../*|*/.|*/..|*/./*|*/../*)
        die "Archive $archive contains unsafe entry path: $entry"
        ;;
    esac
    case "$entry" in
      */) ;;
      *) zip_files=$((zip_files + 1)) ;;
    esac
  done < "$entry_file"

  dups=$(sed 's|/$||' "$entry_file" | LC_ALL=C sort | uniq -d)
  [ -z "$dups" ] || die "Archive $archive contains duplicate entry: $(printf '%s\n' "$dups" | sed -n '1p')"

  while IFS= read -r line <&3 && IFS= read -r entry <&4; do
    mode=${line%% *}
    case "$mode" in
      d*)
        case "$entry" in
          */) ;;
          *) die "Archive $archive has directory entry without trailing slash: $entry" ;;
        esac
        ;;
      -*)
        case "$entry" in
          */) die "Archive $archive has regular entry with trailing slash: $entry" ;;
        esac
        ;;
      \?*)
        ;;
      *)
        die "Archive $archive contains disallowed entry type ($mode): $entry"
        ;;
    esac
  done 3< "$list_file" 4< "$entry_file"

  sed '\|/$|d' "$entry_file" | LC_ALL=C sort > "$entries_out"
  rm -f "$list_file" "$entry_file"

  mkdir -p "$dest"
  # -V preserves VMS ;digits suffixes so renamed entries cannot masquerade as required payload files.
  unzip -q -n -V "$archive" -d "$dest" < /dev/null || die "Failed to unpack $archive"

  bad=$(find "$dest" ! -type f ! -type d)
  [ -z "$bad" ] || die "Archive $archive unpacked disallowed non-regular entry: ${bad#"$dest"/}"
  (cd "$dest" && find . -type f | sed 's|^\./||' | LC_ALL=C sort) > "$unpacked_list"
  unpacked_files=$(wc -l < "$unpacked_list" | tr -d '[:space:]')
  [ "$unpacked_files" = "$zip_files" ] ||
    die "Archive $archive unpacked $unpacked_files files, expected $zip_files"
  cmp -s "$entries_out" "$unpacked_list" ||
    die "Archive $archive unpacked filenames do not match ZIP entry names"
  rm -f "$unpacked_list"
}

# verify_signed_xpi_payload <attested zip> <signed xpi>: unpacks both archives safely and verifies that every file
# in the attested build ZIP is present byte-for-byte (SHA-256) in the signed XPI and that any added files are
# strictly the documented Mozilla signing files under META-INF/.
verify_signed_xpi_payload() {
  local attested_zip=$1 signed_xpi=$2
  local build_unpacked="$work/build-unpacked"
  local signed_unpacked="$work/signed-unpacked"
  local missing extra rel changed

  rm -rf "$build_unpacked" "$signed_unpacked"
  unpack_safe "$attested_zip" "$build_unpacked" "$work/build-files.txt"
  unpack_safe "$signed_xpi" "$signed_unpacked" "$work/signed-files.txt"

  test -s "$work/build-files.txt" || die "Attested build archive $attested_zip contains no files"

  missing=$(LC_ALL=C comm -23 "$work/build-files.txt" "$work/signed-files.txt")
  if [ -n "$missing" ]; then
    die "Signed XPI is missing payload file(s) from attested build: $(printf '%s\n' "$missing" | awk 'NR <= 5 {printf "%s%s", (NR > 1 ? ", " : ""), $0}')"
  fi

  extra=$(LC_ALL=C comm -13 "$work/build-files.txt" "$work/signed-files.txt")
  if [ -n "$extra" ]; then
    while IFS= read -r rel; do
      case "$rel" in
        META-INF/mozilla.rsa|META-INF/mozilla.sf|META-INF/manifest.mf|META-INF/cose.manifest|META-INF/cose.sig) ;;
        *) die "Signed XPI contains unexpected extra file not in attested build: $rel" ;;
      esac
    done <<< "$extra"
  fi

  (
    cd "$build_unpacked" || exit 1
    while IFS= read -r rel; do
      sha256 -- "./$rel" < /dev/null
    done < "$work/build-files.txt"
  ) > "$work/build-sums.txt"
  (
    cd "$signed_unpacked" || exit 1
    while IFS= read -r rel; do
      sha256 -- "./$rel" < /dev/null
    done < "$work/build-files.txt"
  ) > "$work/signed-sums.txt"

  if ! diff -u "$work/build-sums.txt" "$work/signed-sums.txt" > "$work/payload.diff"; then
    changed=$(awk '/^\+/ && !/^\+\+\+/ {f = substr($0, 68); sub(/^\.\//, "", f); if (++n <= 5) printf "%s%s", (n > 1 ? ", " : ""), f}' "$work/payload.diff")
    die "Signed XPI payload differs from attested build ZIP (modified: ${changed:-unknown})"
  fi

  if [ ! -f "$signed_unpacked/META-INF/mozilla.rsa" ] && [ ! -f "$signed_unpacked/META-INF/cose.sig" ]; then
    die "Signed XPI is missing Mozilla signing metadata under META-INF/"
  fi
}

# download_signed_xpi <json file>: downloads the signed .xpi, verifies its payload byte-for-byte against the
# attested build ZIP and its manifest, installs it into $out_dir, and writes SHA256SUMS via write-checksums.sh.
download_signed_xpi() {
  local json_file=$1 download_url staged_xpi xpi signed_version signed_id
  download_url=$(jq -r '.file.url // empty' "$json_file")
  [ -n "$download_url" ] || die "Signed version $BROWSE_VERSION has no file.url"

  # Allow https downloads in production, and loopback $api downloads in tests; send JWT auth only to $api.
  if [[ "$download_url" != https://* ]] && [[ "$download_url" != "$api/"* ]]; then
    die "Refusing unexpected AMO download URL: $download_url"
  fi

  staged_xpi="$work/browse-firefox-$BROWSE_VERSION.xpi"
  rm -f "$staged_xpi"
  if [[ "$download_url" == "$api/"* ]]; then
    write_auth_header
    curl -fsSL --retry 5 --retry-all-errors -H "@$work/auth" -o "$staged_xpi" "$download_url" ||
      die "Failed to download signed XPI from $download_url"
  else
    curl -fsSL --retry 5 --retry-all-errors -o "$staged_xpi" "$download_url" ||
      die "Failed to download signed XPI from $download_url"
  fi

  test -s "$staged_xpi" || die "Downloaded signed XPI is empty: $staged_xpi"
  verify_signed_xpi_payload "$zip" "$staged_xpi"

  signed_version=$(jq -r '.version // empty' "$work/signed-unpacked/manifest.json")
  [ "$signed_version" = "$BROWSE_VERSION" ] || die "Signed XPI has version ${signed_version:-<missing>}, expected $BROWSE_VERSION"
  signed_id=$(jq -r '.browser_specific_settings.gecko.id // empty' "$work/signed-unpacked/manifest.json")
  [ "$signed_id" = "$AMO_ADDON_ID" ] || die "Signed XPI has addon ID ${signed_id:-<missing>}, expected $AMO_ADDON_ID"

  mkdir -p "$out_dir"
  xpi="$out_dir/browse-firefox-$BROWSE_VERSION.xpi"
  mv "$staged_xpi" "$xpi"
  bash "$(dirname "$0")/write-checksums.sh" "$out_dir" > /dev/null
}

build_dir=${1:-}
out_dir=${2:-}
[ -n "$build_dir" ] || die "Usage: publish-amo.sh <build dir> [<out dir>]"

api=$(endpoint "${AMO_API_BASE:-}" https://addons.mozilla.org)
channel=${AMO_CHANNEL:-unlisted}
case "$channel" in
  unlisted|listed) ;;
  *) die "Unsupported AMO_CHANNEL: $channel (expected unlisted or listed)" ;;
esac
poll=${AMO_POLL_SECONDS:-5}
max_polls=${AMO_MAX_POLLS:-120}

stable_version "${BROWSE_VERSION:-}" || die "Not a stable version: ${BROWSE_VERSION:-<empty>}"
zip="$build_dir/browse-firefox-$BROWSE_VERSION.zip"
test -s "$zip" || die "Missing $zip (enable AMO_SIGNING only once the build job packages browse-firefox-$BROWSE_VERSION.zip)"
verify_attestation "$zip"

source_zip="$build_dir/browse-firefox-source-$BROWSE_VERSION.zip"
[ -e "$source_zip" ] || die "Missing $source_zip (enable AMO_SIGNING only once the build job packages browse-firefox-source-$BROWSE_VERSION.zip)"
test -s "$source_zip" || die "Empty source archive: $source_zip"
unzip -tq "$source_zip" > /dev/null 2>&1 || die "Invalid source archive: $source_zip"
verify_attestation "$source_zip"

manifest=$(unzip -p "$zip" manifest.json) || die "Could not read manifest.json from $zip"
packaged=$(jq -r '.version // empty' <<< "$manifest")
[ "$packaged" = "$BROWSE_VERSION" ] || die "$zip has manifest version ${packaged:-<missing>}, not $BROWSE_VERSION"
addon_id=$(jq -r '.browser_specific_settings.gecko.id // empty' <<< "$manifest")
[ -n "$addon_id" ] || die "$zip manifest is missing browser_specific_settings.gecko.id"
if [ -n "${AMO_ADDON_ID:-}" ] && [ "$addon_id" != "$AMO_ADDON_ID" ]; then
  die "$zip has browser_specific_settings.gecko.id $addon_id, not $AMO_ADDON_ID"
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

if dry_run && { [ -z "${AMO_JWT_ISSUER:-}" ] || [ -z "${AMO_JWT_SECRET:-}" ] || [ -z "${AMO_ADDON_ID:-}" ]; }; then
  summary "### Mozilla Add-ons (dry run)" \
    "Would upload $(basename "$zip") ($BROWSE_VERSION) to ${AMO_ADDON_ID:-$addon_id} (channel: $channel)." \
    "Would include source archive $(basename "$source_zip")."
  exit 0
fi

for name in AMO_JWT_ISSUER AMO_JWT_SECRET AMO_ADDON_ID; do
  [ -n "${!name:-}" ] || die "$name is not set (RELEASING.md, one-time setup)"
done

encoded_addon=$(jq -rn --arg v "$AMO_ADDON_ID" '$v | @uri')
encoded_version=$(jq -rn --arg v "$BROWSE_VERSION" '$v | @uri')
addon_url="$api/api/v5/addons/addon/$encoded_addon"

# Idempotency check: inspect the version on AMO before uploading.
request GET "$addon_url/versions/$encoded_version/"
if [ "$http_code" -eq 200 ]; then
  cp "$work/response" "$work/existing.json"
  existing_channel=$(jq -r '.channel // empty' "$work/existing.json")
  existing_disabled=$(jq -r '.is_disabled // false' "$work/existing.json")
  existing_status=$(jq -r '.file.status // empty' "$work/existing.json")

  if [ "$existing_disabled" = true ] || [ "$existing_status" = disabled ]; then
    die "$BROWSE_VERSION is disabled or rejected on AMO ($AMO_ADDON_ID); fix the issue in the Developer Hub and bump the version before releasing again."
  fi
  if [ -n "$existing_channel" ] && [ "$existing_channel" != "$channel" ]; then
    die "$BROWSE_VERSION already exists on AMO under channel $existing_channel, not $channel."
  fi
  if dry_run; then
    summary "### Mozilla Add-ons (dry run)" \
      "$BROWSE_VERSION already exists on AMO ($AMO_ADDON_ID, channel: ${existing_channel:-$channel}, status: ${existing_status:-unknown}). Would skip upload."
    exit 0
  fi
  if [ "$channel" = unlisted ]; then
    if [ -n "$out_dir" ]; then
      existing_ref=$(jq -r '.id // empty' "$work/existing.json")
      [ -n "$existing_ref" ] || existing_ref=$encoded_version
      wait_for_signed "$existing_ref" "$work/existing.json"
      download_signed_xpi "$work/existing.json"
      summary "### Mozilla Add-ons" \
        "$BROWSE_VERSION is already on AMO ($AMO_ADDON_ID, channel: unlisted). Downloaded signed browse-firefox-$BROWSE_VERSION.xpi without re-uploading."
    else
      summary "### Mozilla Add-ons" \
        "$BROWSE_VERSION is already on AMO ($AMO_ADDON_ID, channel: unlisted, status: ${existing_status:-unknown}). Nothing uploaded."
    fi
    exit 0
  fi
  existing_state="submitted"
  if [ "$existing_status" = public ]; then existing_state="published"; fi
  summary "### Mozilla Add-ons" \
    "$BROWSE_VERSION is already $existing_state on AMO ($AMO_ADDON_ID, channel: listed, status: ${existing_status:-unknown}). Nothing uploaded."
  exit 0
elif [ "$http_code" -ne 404 ]; then
  die "GET /api/v5/addons/addon/$encoded_addon/versions/$encoded_version/ failed: $http_code $(error_detail "$work/response")"
fi

if dry_run; then
  summary "### Mozilla Add-ons (dry run)" \
    "Would upload $(basename "$zip") ($BROWSE_VERSION) to $AMO_ADDON_ID (channel: $channel)." \
    "Would include source archive $(basename "$source_zip")."
  exit 0
fi

# 1. Upload the Firefox build for AMO validation.
call POST "$api/api/v5/addons/upload/" -F "upload=@$zip" -F "channel=$channel"
cp "$work/response" "$work/upload.json"
upload_uuid=$(jq -r '.uuid // empty' "$work/upload.json")
[ -n "$upload_uuid" ] || die "AMO upload response missing uuid"
processed=$(jq -r '.processed // false' "$work/upload.json")
valid=$(jq -r '.valid // false' "$work/upload.json")

# 2. Poll until AMO finishes validating the upload.
for ((attempt = 0; attempt < max_polls; attempt++)); do
  [ "$processed" = true ] && break
  sleep "$poll"
  call GET "$api/api/v5/addons/upload/$upload_uuid/"
  cp "$work/response" "$work/upload.json"
  processed=$(jq -r '.processed // false' "$work/upload.json")
  valid=$(jq -r '.valid // false' "$work/upload.json")
done
[ "$processed" = true ] || die "Timed out waiting for AMO validation of upload $upload_uuid"
if [ "$valid" != true ]; then
  die "AMO validation failed for $BROWSE_VERSION: $(validation_errors "$work/upload.json")"
fi
upload_version=$(jq -r '.version // empty' "$work/upload.json")
[ -z "$upload_version" ] || [ "$upload_version" = "$BROWSE_VERSION" ] ||
  die "AMO read version $upload_version from the upload, expected $BROWSE_VERSION."
echo "Validated upload $upload_uuid for $BROWSE_VERSION"

# 3. Create the version, always attaching the attested source archive.
call POST "$addon_url/versions/" -F "upload=$upload_uuid" -F "source=@$source_zip"
cp "$work/response" "$work/version.json"
created_version=$(jq -r '.version // empty' "$work/version.json")
[ -z "$created_version" ] || [ "$created_version" = "$BROWSE_VERSION" ] ||
  die "AMO created version $created_version, expected $BROWSE_VERSION."
version_ref=$(jq -r '.id // empty' "$work/version.json")
[ -n "$version_ref" ] || version_ref=$encoded_version

# 4. Complete per channel: unlisted waits for signing and downloads the .xpi; listed reports review status.
if [ "$channel" = unlisted ]; then
  wait_for_signed "$version_ref" "$work/version.json"
  if [ -n "$out_dir" ]; then
    download_signed_xpi "$work/version.json"
    summary "### Mozilla Add-ons" \
      "Signed $BROWSE_VERSION on AMO ($AMO_ADDON_ID, channel: unlisted) -> browse-firefox-$BROWSE_VERSION.xpi."
  else
    summary "### Mozilla Add-ons" \
      "Signed $BROWSE_VERSION on AMO ($AMO_ADDON_ID, channel: unlisted)."
  fi
else
  created_disabled=$(jq -r '.is_disabled // false' "$work/version.json")
  created_status=$(jq -r '.file.status // "unreviewed"' "$work/version.json")
  if [ "$created_disabled" = true ] || [ "$created_status" = disabled ]; then
    die "$BROWSE_VERSION was disabled or rejected by AMO; check the Developer Hub and bump the version before releasing again."
  fi
  summary "### Mozilla Add-ons" \
    "Submitted $BROWSE_VERSION on AMO ($AMO_ADDON_ID, channel: listed, status: $created_status)."
  if [ "$created_status" = unreviewed ]; then
    summary "It goes live when Mozilla review passes; follow it in the AMO Developer Hub."
  fi
fi