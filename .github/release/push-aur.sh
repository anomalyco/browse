#!/usr/bin/env bash
# push-aur.sh <binaries dir> | check: verifies the Linux x64 and arm64 tarballs from build-binaries against
# SHA256SUMS and their GitHub build-provenance attestation, generates a deterministic PKGBUILD and .SRCINFO for
# opencode-browse-bin (downloading from Anomaly's release service), validates them, and pushes to the AUR with
# AUR_SSH_KEY. With `check`, confirms the AUR accepts AUR_SSH_KEY.
#
# In dry-run mode (BROWSE_DRY_RUN=true), verifies the tarballs and generates/validates PKGBUILD + .SRCINFO without
# requiring AUR_SSH_KEY or pushing. For local tests, AUR_REPO_URL may point to a local bare git repo (absolute path
# or file:/// URL only; refused in GitHub Actions or when AUR_SSH_KEY is set).
. "$(dirname "$0")/lib.sh"

package=opencode-browse-bin
provides_pkg=opencode-browse
pkgdesc='Let your AI agents use your real browser (native MCP server and CLI)'
upstream_url='https://github.com/anomalyco/browse'
aur_host_key='aur.archlinux.org ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIEuBKrPzbawxA/k2g6NcyV5jmqwJ2s+zpgZGZ7tpLIcN'

temporary=$(mktemp -d)
trap 'rm -rf "$temporary"' EXIT

setup_ssh() {
  local ssh_key
  ssh_key=${AUR_SSH_KEY:-${AUR_SSH_PRIVATE_KEY:-}}
  [ -n "$ssh_key" ] || die "Set AUR_SSH_KEY to the AUR SSH private key"
  (umask 077 && printf '%s\n' "$ssh_key" > "$temporary/key")
  printf '%s\n' "$aur_host_key" > "$temporary/known_hosts"
  export GIT_SSH_COMMAND="ssh -i $temporary/key -o IdentitiesOnly=yes -o UserKnownHostsFile=$temporary/known_hosts -o StrictHostKeyChecking=yes"
}

if [ "${1:-}" = check ]; then
  setup_ssh
  # list-repos succeeds only for a registered key; it names the account's packages.
  # shellcheck disable=SC2086 # GIT_SSH_COMMAND is split intentionally into ssh and its options
  $GIT_SSH_COMMAND aur@aur.archlinux.org list-repos
  exit 0
fi

binaries_dir=$(posix "${1:?Usage: push-aur.sh <binaries dir> | check}")
: "${BROWSE_VERSION:?Set BROWSE_VERSION}"
stable_version "$BROWSE_VERSION" || die "Not a stable version: $BROWSE_VERSION"

release='https://anoma.ly/release'
if [ -n "${BROWSE_RELEASE_SERVICE:-}" ]; then
  candidate=${BROWSE_RELEASE_SERVICE%/}
  [ "$candidate" = "$release" ] || die "BROWSE_RELEASE_SERVICE override is not permitted (must be $release): $BROWSE_RELEASE_SERVICE"
fi

sums_file="$binaries_dir/SHA256SUMS"
test -s "$sums_file" || die "Missing $sums_file"

verify_tarball() { # <target> <out-var>
  local target=$1 out_var=$2 name file expected_sum actual_sum bin_mode entries packed_name packed_version
  name="opencode-browse-$target-$BROWSE_VERSION.tgz"
  file="$binaries_dir/$name"
  test -s "$file" || die "Missing $file"

  expected_sum=$(awk -v f="$name" 'substr($0, 67) == f { print substr($0, 1, 64) }' "$sums_file")
  [[ "$expected_sum" =~ ^[0-9a-f]{64}$ ]] || die "Missing $name in $sums_file"
  actual_sum=$(sha256 "$file" | awk '{ print $1 }')
  [ "$actual_sum" = "$expected_sum" ] || die "Checksum mismatch for $name (expected $expected_sum, got $actual_sum)"

  verify_attestation "$file"

  bin_mode=$(tar -tvzf "$file" | awk '$NF == "package/bin/browse" { print $1 }')
  [[ "$bin_mode" == -rwx* ]] || die "$file lacks executable package/bin/browse (mode: ${bin_mode:-missing})"
  entries=$(tar -tzf "$file")
  grep -qx 'package/LICENSE' <<< "$entries" || die "$file lacks package/LICENSE"
  grep -qx 'package/package.json' <<< "$entries" || die "$file lacks package/package.json"

  IFS=$'\t' read -r packed_name packed_version < <(tar -xzOf "$file" package/package.json | jq -r '[.name, .version] | @tsv')
  [ "$packed_name" = "@opencode/browse-$target" ] || die "$file is $packed_name, expected @opencode/browse-$target"
  [ "$packed_version" = "$BROWSE_VERSION" ] || die "$file has version $packed_version, expected $BROWSE_VERSION"

  printf -v "$out_var" '%s' "$actual_sum"
}

sha256_x64=""
sha256_arm64=""
verify_tarball linux-x64 sha256_x64
verify_tarball linux-arm64 sha256_arm64

url_x64="$release/browse/files/$sha256_x64/opencode-browse-linux-x64-$BROWSE_VERSION.tgz"
url_arm64="$release/browse/files/$sha256_arm64/opencode-browse-linux-arm64-$BROWSE_VERSION.tgz"

stage="$temporary/stage"
mkdir -p "$stage"

cat > "$stage/PKGBUILD" <<EOF
# Maintainer: Anomaly <browse@anoma.ly>
pkgname=$package
pkgver=$BROWSE_VERSION
pkgrel=1
pkgdesc='$pkgdesc'
arch=('x86_64' 'aarch64')
url='$upstream_url'
license=('MIT')
depends=('glibc')
provides=('$provides_pkg')
conflicts=('$provides_pkg')
options=('!strip' '!debug')
source_x86_64=("$release/browse/files/$sha256_x64/opencode-browse-linux-x64-\${pkgver}.tgz")
source_aarch64=("$release/browse/files/$sha256_arm64/opencode-browse-linux-arm64-\${pkgver}.tgz")
sha256sums_x86_64=('$sha256_x64')
sha256sums_aarch64=('$sha256_arm64')

package() {
  install -Dm755 "\${srcdir}/package/bin/browse" "\${pkgdir}/usr/bin/browse"
  install -Dm644 "\${srcdir}/package/LICENSE" "\${pkgdir}/usr/share/licenses/\${pkgname}/LICENSE"
}
EOF

cat > "$stage/.SRCINFO" <<EOF
pkgbase = $package
	pkgdesc = $pkgdesc
	pkgver = $BROWSE_VERSION
	pkgrel = 1
	url = $upstream_url
	arch = x86_64
	arch = aarch64
	license = MIT
	depends = glibc
	provides = $provides_pkg
	conflicts = $provides_pkg
	options = !strip
	options = !debug
	source_x86_64 = $url_x64
	sha256sums_x86_64 = $sha256_x64
	source_aarch64 = $url_arm64
	sha256sums_aarch64 = $sha256_arm64

pkgname = $package
EOF

# Validate generated PKGBUILD syntax and PKGBUILD/.SRCINFO parity without executing PKGBUILD.
bash -n "$stage/PKGBUILD" || die "Generated PKGBUILD has a syntax error"
[ "$(sed -n 's/^pkgver=//p' "$stage/PKGBUILD")" = "$BROWSE_VERSION" ] || die "PKGBUILD pkgver mismatch"
[ "$(sed -n 's/^[[:space:]]*pkgver = //p' "$stage/.SRCINFO")" = "$BROWSE_VERSION" ] || die ".SRCINFO pkgver mismatch"
[ "$(sed -n "s/^sha256sums_x86_64=('\([^']*\)')/\1/p" "$stage/PKGBUILD")" = "$sha256_x64" ] || die "PKGBUILD x86_64 checksum mismatch"
[ "$(sed -n 's/^[[:space:]]*sha256sums_x86_64 = //p' "$stage/.SRCINFO")" = "$sha256_x64" ] || die ".SRCINFO x86_64 checksum mismatch"
[ "$(sed -n "s/^sha256sums_aarch64=('\([^']*\)')/\1/p" "$stage/PKGBUILD")" = "$sha256_arm64" ] || die "PKGBUILD aarch64 checksum mismatch"
[ "$(sed -n 's/^[[:space:]]*sha256sums_aarch64 = //p' "$stage/.SRCINFO")" = "$sha256_arm64" ] || die ".SRCINFO aarch64 checksum mismatch"
grep -Fqx "source_x86_64=(\"$release/browse/files/$sha256_x64/opencode-browse-linux-x64-\${pkgver}.tgz\")" "$stage/PKGBUILD" || die "PKGBUILD x86_64 source mismatch"
grep -Fqx $'\tsource_x86_64 = '"$url_x64" "$stage/.SRCINFO" || die ".SRCINFO x86_64 source mismatch"
grep -Fqx "source_aarch64=(\"$release/browse/files/$sha256_arm64/opencode-browse-linux-arm64-\${pkgver}.tgz\")" "$stage/PKGBUILD" || die "PKGBUILD aarch64 source mismatch"
grep -Fqx $'\tsource_aarch64 = '"$url_arm64" "$stage/.SRCINFO" || die ".SRCINFO aarch64 source mismatch"

if [ -n "${AUR_OUT_DIR:-}" ]; then
  out_dir=$(posix "$AUR_OUT_DIR")
  mkdir -p "$out_dir"
  cp "$stage/PKGBUILD" "$stage/.SRCINFO" "$out_dir/"
fi

if dry_run; then
  summary "### AUR (dry run)" "" \
    "Would publish $package $BROWSE_VERSION:" \
    "- x86_64: $url_x64 ($sha256_x64)" \
    "- aarch64: $url_arm64 ($sha256_arm64)"
  exit 0
fi

repo_url="ssh://aur@aur.archlinux.org/$package.git"
if [ -n "${AUR_REPO_URL:-}" ]; then
  [ "${GITHUB_ACTIONS:-false}" != true ] || die "AUR_REPO_URL override is not permitted in GitHub Actions"
  if [ -n "${AUR_SSH_KEY:-}" ] || [ -n "${AUR_SSH_PRIVATE_KEY:-}" ]; then
    die "AUR_REPO_URL override cannot be combined with AUR_SSH_KEY"
  fi
  case "$AUR_REPO_URL" in
    /* | file:///*) repo_url=$AUR_REPO_URL ;;
    *) die "AUR_REPO_URL must be an absolute local path or file:/// URL: $AUR_REPO_URL" ;;
  esac
else
  setup_ssh
fi

if [ -n "$(git ls-remote --heads "$repo_url" master)" ]; then
  git clone -q --branch master --single-branch "$repo_url" "$temporary/aur"
else
  git clone -q "$repo_url" "$temporary/aur"
fi

cp "$stage/PKGBUILD" "$stage/.SRCINFO" "$temporary/aur/"
cd "$temporary/aur" || exit 1
git add PKGBUILD .SRCINFO
if git diff --cached --quiet; then
  summary "The AUR already has $package $BROWSE_VERSION."
  exit 0
fi

git -c user.name='browse release' -c user.email='browse@anoma.ly' -c commit.gpgsign=false commit -qm "Update to $BROWSE_VERSION"
git push -q origin HEAD:master
summary "AUR: https://aur.archlinux.org/packages/$package ($BROWSE_VERSION)"
