#!/usr/bin/env bash
# publish-release-service.sh <build dir> <binaries dir> [<macOS signed dir>] [<Windows signed dir>] [<Firefox signed dir>]:
# publishes this run to Anomaly's release service, https://anoma.ly/release (github.com/anomalyco/release,
# docs/publishing.md), through its shared client: a one-hour publish session from the job's GitHub OIDC token (no
# secrets), content-addressed uploads, retries, and a check of every published file. The service admits this workflow on
# refs/heads/dev in environment release (scripts/release-registry.json, registered there as registry/browse.json).
#
# Every channel publishes both artifacts:
#
#   extension  chromium   the extension zip: browse-extension-<version>.zip, the store build on stable and the unpacked
#                         one on dev
#              firefox    optional: browse-firefox-<version>.xpi from <Firefox signed dir> (AMO-signed unlisted build)
#   cli        one target per binary (the same eleven targets as @opencode/browse-<target>), npm's darwin is the
#              service's macos: opencode-browse-<target>-<version>.tgz
#
# A signed macOS or Windows tarball (sign-macos.sh, repack-windows.sh) replaces the unsigned one of the same name: the
# macOS targets then come only from <macOS signed dir> and the Windows ones only from <Windows signed dir>, as
# publish-npm.sh routes them. Publishing the version the channel already has succeeds only when the service has exactly
# these files, so a rerun is safe. A dry run prints the artifact/channel/target/file list and publishes nothing.
. "$(dirname "$0")/lib.sh"

release=${BROWSE_RELEASE_SERVICE:-https://anoma.ly/release}
release=${release%/}
build_dir=$1
binaries_dir=$2
signed_dir=${3:-}
signed_windows_dir=${4:-}
signed_firefox_dir=${5:-}
: "${NOTES_URL:?Set NOTES_URL}"
case "$BROWSE_CHANNEL" in
  dev) channel=dev ;;
  latest) channel=stable ;;
  *) die "Unknown channel $BROWSE_CHANNEL" ;;
esac
extension="browse-extension-$BROWSE_VERSION.zip"
[[ "$BROWSE_VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]] || die "Not a release version: $BROWSE_VERSION"
if [ "$channel" = stable ]; then stable_version "$BROWSE_VERSION" || die "Not a stable version: $BROWSE_VERSION"; fi

# The install script's targets (install); keep in step with scripts/npm-package.ts and publish-npm.sh.
targets="linux-x64 linux-x64-baseline linux-arm64 linux-x64-musl linux-x64-baseline-musl linux-arm64-musl darwin-arm64 darwin-x64 darwin-x64-baseline windows-x64 windows-x64-baseline"

service_target() {
  case "$1" in
    darwin-*) printf '%s' "macos-${1#darwin-}" ;;
    *) printf '%s' "$1" ;;
  esac
}

# target_file <npm target>: the tarball this run publishes. A signed platform's targets must come from its signed dir,
# the way publish-npm.sh routes them (the caller dies if one is missing); without a signed dir they come from
# <binaries dir>.
target_file() {
  local name="opencode-browse-$1-$BROWSE_VERSION.tgz" dir=""
  case "$1" in
    darwin-*) dir=$signed_dir ;;
    windows-*) dir=$signed_windows_dir ;;
  esac
  if [ -n "$dir" ]; then
    printf '%s' "$dir/$name"
  else
    printf '%s' "$binaries_dir/$name"
  fi
}

files=""
for target in $targets; do
  file=$(target_file "$target")
  test -s "$file" || die "Missing $file"
  files="$files $file"
done
test -s "$build_dir/$extension" || die "Missing $build_dir/$extension"
files="$build_dir/$extension$files"
firefox_file=""
if [ -n "$signed_firefox_dir" ]; then
  firefox_file="$signed_firefox_dir/browse-firefox-$BROWSE_VERSION.xpi"
  test -s "$firefox_file" || die "Missing $firefox_file"
fi

if dry_run; then
  summary "### Release service (dry run)" "" "Would publish $BROWSE_VERSION to $release/browse ($channel):"
  summary "- extension $channel chromium $(basename "$build_dir/$extension")"
  [ -z "$firefox_file" ] || summary "- extension $channel firefox $(basename "$firefox_file")"
  for target in $targets; do
    summary "- cli $channel $(service_target "$target") $(basename "$(target_file "$target")")"
  done
  exit 0
fi
# Attest build artifacts (the AMO-signed .xpi is produced after attest and verified via SHA256SUMS digest on download).
for file in $files; do verify_attestation "$file"; done

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
curl -fsSL --retry 5 --retry-all-errors "$release/client.sh" -o "$work/client.sh"
client() { RELEASE=$release bash "$work/client.sh" "$@"; }

jq -n --arg channel "$channel" --arg version "$BROWSE_VERSION" --arg notes_url "$NOTES_URL" \
  '{channel: $channel, version: $version, notes_url: $notes_url, distributions: [{kind: "direct"}]}' > "$work/release.json"

publish() { # <artifact> <target=file>...
  artifact=$1
  shift
  set -- "$@" --app browse --artifact "$artifact" --release "$work/release.json" \
    --out "$work/manifest-$artifact.json" --verify-downloads
  # Publishing is idempotent (a rerun skips files the service already has), so retry a transient network error
  # instead of failing the job, for example a connection reset while the client re-downloads files to verify them.
  local attempt delay status
  delay=10
  for attempt in 1 2 3; do
    if client publish "$@"; then
      return 0
    else
      status=$?
    fi
    if [ "$attempt" -eq 3 ]; then return "$status"; fi
    echo "publish $artifact: attempt $attempt failed (exit $status); retrying in ${delay}s" >&2
    sleep "$delay"
    delay=30
  done
}
if [ -n "$firefox_file" ]; then
  publish extension --target "chromium=$build_dir/$extension" --target "firefox=$firefox_file"
else
  publish extension --target "chromium=$build_dir/$extension"
fi
set --
for target in $targets; do
  set -- "$@" --target "$(service_target "$target")=$(target_file "$target")"
done
publish cli "$@"

if [ -n "$firefox_file" ]; then
  summary "### Release service ($channel)" "" \
    "- Extension (Chromium): $release/browse/extension/$channel/chromium" \
    "- Extension (Firefox): $release/browse/extension/$channel/firefox" \
    "- CLI: $release/browse/cli/$channel/<target>"
else
  summary "### Release service ($channel)" "" \
    "- Extension: $release/browse/extension/$channel/chromium" \
    "- CLI: $release/browse/cli/$channel/<target>"
fi
for manifest in "$work"/manifest-*.json; do
  summary "" "#### $(basename "$manifest")" '```json' "$(cat "$manifest")" '```'
done
