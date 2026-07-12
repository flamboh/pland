#!/bin/sh

set -eu

tag="${1:-${GITHUB_REF_NAME:-}}"
[ -n "$tag" ] || {
  printf 'release version check: expected a tag argument\n' >&2
  exit 1
}

case "$tag" in
  v*) tag_version=${tag#v} ;;
  *)
    printf 'release version check: tag must start with v: %s\n' "$tag" >&2
    exit 1
    ;;
esac

package_id=$(cargo pkgid --locked)
package_version=$(printf '%s\n' "$package_id" | sed 's/.*[#@]//')

if [ "$tag_version" != "$package_version" ]; then
  printf 'release version check: tag %s does not match Cargo.toml version %s\n' "$tag" "$package_version" >&2
  exit 1
fi

printf 'Release tag %s matches Cargo.toml version %s.\n' "$tag" "$package_version"
