#!/usr/bin/env bash
# Both release entry points use the tagged commit, including annotated tags.
set -euo pipefail

tag="${1:?usage: advance-release-branch.sh fvid-vVERSION}"
[[ "$tag" == fvid-v* ]] || { echo "Expected a fvid-v tag" >&2; exit 1; }
# Reject prerelease tags (-alpha, -rc, etc.) so refs/heads/release stays stable.
[[ "$tag" != *-* || "${tag#fvid-v}" != *-* ]] || { echo "Refusing to advance release branch for prerelease tag: $tag" >&2; exit 1; }
git check-ref-format "refs/tags/$tag"
commit="$(git rev-parse --verify "refs/tags/${tag}^{commit}")"
if [[ -n "${EXPECTED_SHA:-}" && "$commit" != "$EXPECTED_SHA" ]]; then
    echo "Tag $tag moved from expected commit $EXPECTED_SHA to $commit" >&2
    exit 1
fi
if git rev-parse --verify --quiet origin/main >/dev/null; then
    git merge-base --is-ancestor "$commit" origin/main || {
        echo "Tagged commit $commit is not an ancestor of origin/main" >&2
        exit 1
    }
fi
# An ordinary push creates the branch or advances it; an older/divergent tag
# cannot roll the release branch back. Repeating the same release is harmless.
git push origin "$commit:refs/heads/release"
echo "release -> $commit ($tag)"
