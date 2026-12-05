#!/bin/sh
# Print the version after $1 (e.g. 0.13.0) for the commit subjects on stdin,
# or nothing when none of them calls for a release. Subjects follow
# commit-template.txt ("[ TYPE ] Scope: ..."):
#   [ FEAT ]                         -> next minor: 0.13.0 -> 0.14.0
#   [ FIX ], [ PATCHSEC ], [ PERF ]  -> next patch: 0.13.0 -> 0.13.1
#   anything else (CI, DOCS, CHORE, TEST, REFACTOR, ...) -> no release
set -eu
last=${1#v}
case "$last" in
  [0-9]*.[0-9]*.[0-9]*) ;;
  *) echo "next-version: '$1' isn't a version like 0.13.0" >&2; exit 2 ;;
esac
major=${last%%.*}
rest=${last#*.}
minor=${rest%%.*}
patch=${rest#*.}
patch=${patch%%[-+]*}
subjects=$(cat)
if printf '%s\n' "$subjects" | grep -Eq '^\[ *FEAT *\]'; then
  echo "$major.$((minor + 1)).0"
elif printf '%s\n' "$subjects" | grep -Eq '^\[ *(FIX|PATCHSEC|PERF) *\]'; then
  echo "$major.$minor.$((patch + 1))"
fi
