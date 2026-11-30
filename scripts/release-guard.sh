#!/bin/sh
# release-guard.sh TAG: decides what a pushed tag may publish. Ship and Gaia
# carry this same script.
#
#   vX.Y.Z-rc.N  a release candidate: published as a pre-release, which the
#                gate runs on. Prints "candidate".
#   vX.Y.Z       a release: allowed only on a commit a candidate of the same
#                version was cut from, so nothing is released that was not
#                first a candidate. Prints "release".
#
# Any other tag, or a release with no candidate on its commit, exits 1.
# Run in a checkout of the tagged commit. RELEASE_GUARD_REMOTE names the
# remote whose tags are read (default: origin).
set -eu

tag=${1:?usage: release-guard.sh TAG}
remote=${RELEASE_GUARD_REMOTE:-origin}

fail() {
	echo "release-guard: $*" >&2
	exit 1
}

if printf '%s\n' "$tag" | grep -Eq '^v[0-9]+\.[0-9]+\.[0-9]+-rc\.[0-9]+$'; then
	echo candidate
	exit 0
fi
printf '%s\n' "$tag" | grep -Eq '^v[0-9]+\.[0-9]+\.[0-9]+$' ||
	fail "tag $tag is neither a release (vX.Y.Z) nor a release candidate (vX.Y.Z-rc.N)"

head=$(git rev-parse HEAD)
# Lightweight tags list the commit; annotated ones list it on the ^{} line.
candidates=$(git ls-remote --tags "$remote" "refs/tags/$tag-rc.*") ||
	fail "cannot read the tags of $remote"
if ! printf '%s\n' "$candidates" | awk '{ print $1 }' | grep -qx "$head"; then
	fail "no release candidate of $tag was cut from this commit ($head): tag $tag-rc.1 first, run the gate on it, then tag $tag on the same commit"
fi
echo release
